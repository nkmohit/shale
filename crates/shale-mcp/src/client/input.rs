//! User input requested by the server while a tool call runs.
//!
//! The protocol has three shapes for this and all of them end up in the same
//! [`ElicitationBroker`]:
//!
//! * `elicitation/create` sent as a server request (up to 2025-11-25). The tool
//!   call stays open while the user answers.
//! * Error `-32042` listing pages to visit (2025-11-25). The call has ended and
//!   is retried afterwards.
//! * A result with `resultType: "input_required"` (2026-07-28). The call has
//!   ended and is retried with the answers in `inputResponses`.

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use shale_core::{
    ConversationId, ElicitationId, ElicitationKind, ElicitationRequest, ElicitationResponse,
};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, watch};

use super::{CallContext, McpClient, lock};
use crate::elicitation::{
    ELICITATION_TIMEOUT, ElicitationBroker, ParsedElicitation, RefusedForm, Rejection,
    parse_request,
};
use crate::error::{ErrorLogPolicy, McpError, McpResult};
use crate::jsonrpc::{RequestId, codes, error_reply, result_reply};
use crate::protocol::{ResultType, result_type};
use crate::transport::ELICITATION_CREATE_METHOD;

/// Times one tool call may come back asking for more input.
const MAX_INPUT_ROUNDS: u32 = 10;
/// Questions one interrupted tool call may ask at once.
const MAX_REQUESTS_PER_ROUND: usize = 8;
/// Prompts accepted from one server per [`PROMPT_WINDOW`]. People do not answer
/// faster than this, so a server above it is spamming.
const MAX_PROMPTS_PER_WINDOW: usize = 10;
const PROMPT_WINDOW: Duration = Duration::from_secs(60);
/// Questions from one server that may be open at the same time.
const MAX_OPEN_QUESTIONS: usize = 3;
const TOO_MANY_OPEN: &str =
    "too many open questions: the user has to answer the earlier ones first";
/// Refusals that may wait until the server reads them. A server that sends
/// requests without reading gets no answer to the rest.
const MAX_WAITING_REFUSALS: usize = 16;
/// Longest wait for the server to take a reply. A tool call's deadline is
/// paused until then, so this must end.
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
/// Times in a row a tool call may be sent again because the server wanted
/// nothing but its own `requestState` back.
const MAX_STATE_ROUND_TRIPS: u32 = 3;
/// First pause before retrying a call that returned only `requestState`.
const RETRY_DELAY: Duration = Duration::from_millis(250);

/// A running `tools/call`.
struct ActiveCall {
    context: CallContext,
    /// Number of prompts that currently pause the call's deadline.
    waiting: Arc<watch::Sender<usize>>,
    /// Never sent to. Dropping it tells prompts that the call has ended.
    ended: watch::Sender<()>,
}

type NotifierMap<K> = Arc<Mutex<HashMap<K, Arc<Notify>>>>;

/// Per-client bookkeeping for requests that need the user.
pub(super) struct InputState {
    server_name: String,
    broker: Option<ElicitationBroker>,
    active_calls: Mutex<HashMap<u64, ActiveCall>>,
    /// Server requests being answered, so the server can cancel them.
    server_requests: NotifierMap<RequestId>,
    /// Pages in progress by `elicitationId`.
    open_pages: NotifierMap<String>,
    recent_prompts: Mutex<VecDeque<Instant>>,
    /// One permit per question that is open, see [`MAX_OPEN_QUESTIONS`].
    open_questions: Arc<Semaphore>,
    /// One permit per refusal being sent, see [`MAX_WAITING_REFUSALS`].
    waiting_refusals: Arc<Semaphore>,
    /// Set once the connection has ended, which ends every question.
    disconnected: watch::Sender<bool>,
    /// Withholds server text once the server has received something that the
    /// user typed or chose, because it may repeat it in any later message.
    log_policy: ErrorLogPolicy,
}

/// Removes an [`ActiveCall`] when its request ends for any reason.
pub(super) struct ActiveCallGuard<'a> {
    calls: &'a Mutex<HashMap<u64, ActiveCall>>,
    id: u64,
    waiting: watch::Receiver<usize>,
}

impl ActiveCallGuard<'_> {
    pub(super) fn waiting_for_user(&self) -> watch::Receiver<usize> {
        self.waiting.clone()
    }
}

impl Drop for ActiveCallGuard<'_> {
    fn drop(&mut self) {
        lock(self.calls).remove(&self.id);
    }
}

/// Pauses the deadline of one tool call until dropped.
struct PauseDeadline(Arc<watch::Sender<usize>>);

impl PauseDeadline {
    fn new(waiting: Arc<watch::Sender<usize>>) -> Self {
        waiting.send_modify(|count| *count += 1);
        Self(waiting)
    }
}

impl Drop for PauseDeadline {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count = count.saturating_sub(1));
    }
}

/// The tool calls a server request can belong to.
struct RequestOwner {
    tool_name: Option<String>,
    conversation_id: Option<ConversationId>,
    ended: Vec<watch::Receiver<()>>,
    _pauses: Vec<PauseDeadline>,
}

impl RequestOwner {
    /// Resolves once every tool call that could own the request has ended.
    async fn ended(&mut self) {
        for call in &mut self.ended {
            while call.changed().await.is_ok() {}
        }
    }
}

/// Registers a notifier in a map and removes it on drop.
struct Registration<K: Hash + Eq> {
    map: NotifierMap<K>,
    key: K,
    notify: Arc<Notify>,
}

impl<K: Hash + Eq + Clone> Registration<K> {
    /// Returns `None` when `key` is already in use.
    fn new(map: &NotifierMap<K>, key: K) -> Option<Self> {
        let notify = Arc::new(Notify::new());
        {
            let mut entries = lock(map);
            if entries.contains_key(&key) {
                return None;
            }
            entries.insert(key.clone(), Arc::clone(&notify));
        }
        Some(Self {
            map: Arc::clone(map),
            key,
            notify,
        })
    }
}

impl<K: Hash + Eq> Drop for Registration<K> {
    fn drop(&mut self) {
        lock(&self.map).remove(&self.key);
    }
}

/// Resolves when the server reports the page as done. Never resolves for pages
/// without an id, which cannot be reported.
async fn page_completed(page: Option<&Registration<String>>) {
    match page {
        Some(page) => page.notify.notified().await,
        None => std::future::pending().await,
    }
}

impl InputState {
    pub(super) fn new(server_name: String, broker: Option<ElicitationBroker>) -> Self {
        Self {
            server_name,
            broker,
            active_calls: Mutex::default(),
            server_requests: Arc::default(),
            open_pages: Arc::default(),
            recent_prompts: Mutex::default(),
            open_questions: Arc::new(Semaphore::new(MAX_OPEN_QUESTIONS)),
            waiting_refusals: Arc::new(Semaphore::new(MAX_WAITING_REFUSALS)),
            disconnected: watch::channel(false).0,
            log_policy: ErrorLogPolicy::default(),
        }
    }

    pub(super) const fn can_ask(&self) -> bool {
        self.broker.is_some()
    }

    /// Ends every open question, because its answer has nowhere to go.
    pub(super) fn disconnect(&self) {
        self.disconnected.send_replace(true);
    }

    pub(super) fn is_disconnected(&self) -> bool {
        *self.disconnected.borrow()
    }

    async fn disconnected(&self) {
        let mut disconnected = self.disconnected.subscribe();
        // The sender lives as long as `self`, so this cannot fail.
        let _ = disconnected.wait_for(|ended| *ended).await;
    }

    /// Describes `err` for the log. Server text is left out once the server
    /// could repeat an answer in it.
    pub(super) fn loggable(&self, err: &McpError) -> String {
        self.log_policy.loggable(err)
    }

    /// Whether server text stays out of the log, see [`Self::loggable`].
    pub(super) fn withholds_server_text(&self) -> bool {
        self.log_policy.withholds_server_text()
    }

    /// The policy behind [`Self::loggable`], for tasks that outlive a borrow.
    pub(super) fn log_policy(&self) -> ErrorLogPolicy {
        self.log_policy.clone()
    }

    /// Client capabilities, sent with `initialize` or with every modern
    /// request. Elicitation is offered only when someone can answer. Roots and sampling are deprecated and left out.
    pub(super) fn capabilities(&self) -> Value {
        if self.can_ask() {
            json!({"elicitation": {"form": {}, "url": {}}})
        } else {
            json!({})
        }
    }

    pub(super) fn begin_call(&self, id: u64, context: &CallContext) -> ActiveCallGuard<'_> {
        let (waiting_tx, waiting) = watch::channel(0);
        lock(&self.active_calls).insert(
            id,
            ActiveCall {
                context: context.clone(),
                waiting: Arc::new(waiting_tx),
                ended: watch::channel(()).0,
            },
        );
        ActiveCallGuard {
            calls: &self.active_calls,
            id,
            waiting,
        }
    }

    /// Finds the tool call behind a server request and pauses its deadline.
    ///
    /// Without an `origin` (stdio) every running call is a candidate. The
    /// prompt then names a tool only when there is no ambiguity.
    fn owner_of(&self, origin: Option<u64>) -> Option<RequestOwner> {
        let calls = lock(&self.active_calls);
        let candidates: Vec<&ActiveCall> = match origin {
            Some(id) => calls.get(&id).into_iter().collect(),
            None => calls.values().collect(),
        };
        let first = candidates.first()?;
        let same_conversation = candidates
            .iter()
            .all(|call| call.context.conversation_id == first.context.conversation_id);
        Some(RequestOwner {
            tool_name: (candidates.len() == 1).then(|| first.context.tool_name.clone()),
            conversation_id: first.context.conversation_id.filter(|_| same_conversation),
            ended: candidates.iter().map(|c| c.ended.subscribe()).collect(),
            _pauses: candidates
                .iter()
                .map(|c| PauseDeadline::new(Arc::clone(&c.waiting)))
                .collect(),
        })
    }

    /// Counts a prompt against the server's rate limit.
    fn admit_prompt(&self) -> bool {
        let now = Instant::now();
        let mut recent = lock(&self.recent_prompts);
        while recent
            .front()
            .is_some_and(|at| now.duration_since(*at) >= PROMPT_WINDOW)
        {
            recent.pop_front();
        }
        if recent.len() >= MAX_PROMPTS_PER_WINDOW {
            return false;
        }
        recent.push_back(now);
        true
    }

    /// Handles `notifications/cancelled` for a request the server sent.
    pub(super) fn cancel_server_request(&self, params: Option<&Value>) {
        let id = match params.and_then(|p| p.get("requestId")) {
            Some(Value::Number(n)) => RequestId::Number(n.clone()),
            Some(Value::String(s)) => RequestId::Str(s.clone()),
            _ => return,
        };
        if let Some(request) = lock(&self.server_requests).get(&id) {
            request.notify_one();
        }
    }

    /// Handles `notifications/elicitation/complete`. Unknown ids are ignored.
    pub(super) fn complete_url(&self, params: Option<&Value>) {
        if let Some(id) = params
            .and_then(|p| p.get("elicitationId"))
            .and_then(Value::as_str)
            && let Some(page) = lock(&self.open_pages).get(id)
        {
            page.notify_one();
        }
    }

    fn watch_page(&self, elicitation_id: Option<&String>) -> Option<Registration<String>> {
        Registration::new(&self.open_pages, elicitation_id?.clone())
    }
}

/// How a tool call ended.
pub(super) enum CallOutcome {
    /// The server answered, or the request failed.
    Finished(McpResult<Value>),
    /// The call needs input it did not get. The text goes to the model.
    Stopped(String),
}

/// An `elicitation/create` request that may be shown to the user.
struct Question {
    elicitation: ParsedElicitation,
    owner: RequestOwner,
    permit: OwnedSemaphorePermit,
}

/// Whether to call the tool again after the user was asked.
enum Next {
    Retry(Value),
    /// Nothing was asked. The server only wants its state back.
    RetryUnasked(Value),
    Stop(String),
}

impl McpClient {
    /// Runs `tools/call`, asking the user and retrying as often as needed.
    pub(super) async fn call_with_input(
        &self,
        params: Value,
        timeout: Duration,
        call: &CallContext,
    ) -> CallOutcome {
        let mut attempt = params.clone();
        let mut rounds = 0;
        let mut unasked_rounds = 0;
        loop {
            let result = self
                .request("tools/call", Some(attempt), timeout, Some(call))
                .await;
            // Each shape belongs to one era. In the other one it is an ordinary
            // result or error.
            let modern = self.modern_version().is_some();
            let next = match result {
                Ok(value) if modern => match result_type(&value) {
                    Ok(ResultType::InputRequired) => {
                        self.collect_input(&params, &value, call).await
                    }
                    Ok(ResultType::Complete) => return CallOutcome::Finished(Ok(value)),
                    Err(err) => return CallOutcome::Finished(Err(err)),
                },
                Err(McpError::UrlElicitationRequired { message, data })
                    if !modern && self.input.can_ask() =>
                {
                    self.visit_required_pages(&params, message, data.as_ref(), call)
                        .await
                }
                other => return CallOutcome::Finished(other),
            };
            attempt = match next {
                Next::Stop(reason) => return CallOutcome::Stopped(reason),
                Next::Retry(next) => {
                    unasked_rounds = 0;
                    next
                }
                Next::RetryUnasked(next) => {
                    unasked_rounds += 1;
                    if unasked_rounds > MAX_STATE_ROUND_TRIPS {
                        return CallOutcome::Stopped(
                            "tool call failed: the server kept asking to repeat the call without \
                             completing it"
                                .to_owned(),
                        );
                    }
                    // Nobody slowed this round down, so do not retry in a tight loop.
                    tokio::time::sleep(RETRY_DELAY * 2_u32.pow(unasked_rounds - 1)).await;
                    next
                }
            };
            rounds += 1;
            if rounds > MAX_INPUT_ROUNDS {
                return CallOutcome::Stopped(format!(
                    "tool call stopped: the server asked for more input {MAX_INPUT_ROUNDS} times \
                     without finishing"
                ));
            }
        }
    }

    /// Answers the `inputRequests` of an `input_required` result.
    async fn collect_input(&self, params: &Value, result: &Value, call: &CallContext) -> Next {
        let malformed =
            |what: &str| Next::Stop(format!("tool call stopped: the server sent {what}"));
        let state = match result.get("requestState") {
            None => None,
            Some(Value::String(state)) => Some(state),
            Some(_) => return malformed("an invalid `requestState`"),
        };
        let requests = match result.get("inputRequests") {
            None => None,
            Some(Value::Object(requests)) if requests.len() <= MAX_REQUESTS_PER_ROUND => {
                Some(requests)
            }
            Some(_) => return malformed("invalid or too many input requests"),
        };

        let asks = requests.is_some_and(|requests| !requests.is_empty());
        if asks && !self.input.can_ask() {
            return Next::Stop(
                "tool call stopped: the server needs input from the user, which is not \
                 available here"
                    .to_owned(),
            );
        }

        // Vet everything first, so the user is not asked questions whose
        // answers would be thrown away.
        let mut parsed = Vec::new();
        for (key, request) in requests.into_iter().flatten() {
            if request.get("method").and_then(Value::as_str) != Some(ELICITATION_CREATE_METHOD) {
                return malformed("an input request that Shale does not support");
            }
            match parse_request(request.get("params")) {
                Ok(elicitation) => parsed.push((key, elicitation)),
                Err(rejection) => {
                    self.report_refused_form(&rejection);
                    return Next::Stop(format!(
                        "tool call stopped: refused the server's request for input: {}",
                        rejection.message
                    ));
                }
            }
        }

        let mut responses = Map::new();
        let mut cancelled = false;
        for (key, elicitation) in parsed {
            let kind = elicitation.kind.clone();
            // Dismissing one question dismisses the rest of the round.
            let response = if cancelled {
                ElicitationResponse::Cancel
            } else {
                match self.ask_and_follow_up(elicitation, call).await {
                    Ok(response) => response,
                    Err(reason) => return Next::Stop(reason),
                }
            };
            cancelled = response == ElicitationResponse::Cancel;
            responses.insert(key.clone(), response.to_result(&kind));
        }

        let mut retry = params.clone();
        if let Some(object) = retry.as_object_mut() {
            if requests.is_some() {
                object.insert("inputResponses".to_owned(), Value::Object(responses));
            }
            // Opaque to the client and echoed only when present.
            if let Some(state) = state {
                object.insert("requestState".to_owned(), json!(state));
            }
        }
        if asks {
            Next::Retry(retry)
        } else if state.is_some() {
            Next::RetryUnasked(retry)
        } else {
            malformed("a request for input without saying what it needs")
        }
    }

    /// Walks the user through the pages listed in a `-32042` error.
    async fn visit_required_pages(
        &self,
        params: &Value,
        message: String,
        data: Option<&Value>,
        call: &CallContext,
    ) -> Next {
        let Some(entries) = data
            .and_then(|data| data.get("elicitations"))
            .and_then(Value::as_array)
            .filter(|entries| (1..=MAX_REQUESTS_PER_ROUND).contains(&entries.len()))
        else {
            return Next::Stop(message);
        };
        let mut pages = Vec::with_capacity(entries.len());
        for entry in entries {
            match parse_request(Some(entry)) {
                Ok(page) if matches!(page.kind, ElicitationKind::Url { .. }) => pages.push(page),
                Ok(_) => return Next::Stop(message),
                Err(Rejection { message, .. }) => {
                    return Next::Stop(format!(
                        "tool call stopped: refused the server's link: {message}"
                    ));
                }
            }
        }
        for page in pages {
            match self.ask_and_follow_up(page, call).await {
                Ok(ElicitationResponse::Accept { .. }) => {}
                Ok(_) => {
                    return Next::Stop(format!(
                        "tool call stopped: the user did not complete a step the server \
                         requires: {message}"
                    ));
                }
                Err(reason) => return Next::Stop(reason),
            }
        }
        Next::Retry(params.clone())
    }

    /// Asks one question for a call that will be retried. After a link is
    /// opened, waits until the user or the server says that the page is done.
    /// `Err` carries the reason to stop.
    async fn ask_and_follow_up(
        &self,
        elicitation: ParsedElicitation,
        call: &CallContext,
    ) -> Result<ElicitationResponse, String> {
        let Ok(_open) = Arc::clone(&self.input.open_questions).try_acquire_owned() else {
            return Err(format!("tool call stopped: {TOO_MANY_OPEN}"));
        };
        if !self.input.admit_prompt() {
            return Err("tool call stopped: the server asks for input too often".to_owned());
        }
        let page = self.input.watch_page(elicitation.elicitation_id.as_ref());
        let follow_up = match &elicitation.kind {
            ElicitationKind::Url { url, host, .. } => Some(ParsedElicitation {
                message: elicitation.message.clone(),
                kind: ElicitationKind::UrlFollowUp {
                    url: url.clone(),
                    host: host.clone(),
                },
                elicitation_id: None,
            }),
            _ => None,
        };
        let tool = Some(call.tool_name.clone());
        let ask = async {
            let response = self
                .prompt(elicitation, tool.clone(), call.conversation_id)
                .await;
            match (&response, follow_up) {
                (ElicitationResponse::Accept { .. }, Some(follow_up)) => {
                    tokio::select! {
                        () = page_completed(page.as_ref()) => response,
                        done = self.prompt(follow_up, tool, call.conversation_id) => done,
                    }
                }
                _ => response,
            }
        };
        // No request is in flight here, so nothing else would notice that the
        // server is gone.
        tokio::select! {
            response = ask => {
                self.note_entered_text(&response);
                Ok(response)
            }
            () = self.input.disconnected() => {
                Err("tool call stopped: the server was disconnected".to_owned())
            }
        }
    }

    /// Shows a vetted request, attributed to this server.
    async fn prompt(
        &self,
        elicitation: ParsedElicitation,
        tool_name: Option<String>,
        conversation_id: Option<ConversationId>,
    ) -> ElicitationResponse {
        let Some(broker) = &self.input.broker else {
            return ElicitationResponse::Cancel;
        };
        broker
            .ask(ElicitationRequest {
                id: ElicitationId::new(),
                server_id: self.server_id.clone(),
                server_name: self.input.server_name.clone(),
                tool_name,
                conversation_id,
                message: elicitation.message,
                kind: elicitation.kind,
            })
            .await
    }

    /// From now on the server may repeat what the user entered, so its text
    /// stays out of the log.
    fn note_entered_text(&self, response: &ElicitationResponse) {
        if matches!(response, ElicitationResponse::Accept { content } if !content.is_empty()) {
            self.input.log_policy.withhold_server_text();
            self.transport.stop_logging_server_text();
        }
    }

    /// Tells the user that a form was refused because it asks for a secret.
    /// Counts as a prompt, so a server cannot flood the user with these.
    fn report_refused_form(&self, rejection: &Rejection) {
        if rejection.asks_for_secret
            && let Some(broker) = &self.input.broker
            && self.input.admit_prompt()
        {
            broker.report_refused_form(RefusedForm {
                server_name: self.input.server_name.clone(),
            });
        }
    }

    /// Answers an `elicitation/create` server request in the background.
    pub(super) fn answer_elicitation(
        self: Arc<Self>,
        id: RequestId,
        params: Option<&Value>,
        origin: Option<u64>,
    ) {
        // Register before returning to the event loop, so a cancellation that
        // follows right behind finds the request.
        let Some(registration) = Registration::new(&self.input.server_requests, id.clone()) else {
            // A resumed stream can deliver a request twice. The user is still
            // answering the first copy, and an error would end it.
            tracing::debug!(server = %self.server_id, "ignoring repeated mcp elicitation request");
            return;
        };
        let question = match self.admit_question(params, origin) {
            Ok(question) => question,
            Err(rejection) => {
                tracing::debug!(
                    server = %self.server_id,
                    code = rejection.code,
                    "refused mcp elicitation request"
                );
                self.report_refused_form(&rejection);
                self.refuse(&id, &rejection);
                return;
            }
        };
        tokio::spawn(async move {
            tokio::select! {
                // A cancelled request gets no response.
                () = registration.notify.notified() => {}
                () = self.input.disconnected() => {}
                () = self.elicit(&id, question) => {}
            }
        });
    }

    /// Decides whether the user is asked at all.
    fn admit_question(
        &self,
        params: Option<&Value>,
        origin: Option<u64>,
    ) -> Result<Question, Rejection> {
        let refused = |message: &str| Rejection {
            code: codes::INVALID_REQUEST,
            message: message.to_owned(),
            asks_for_secret: false,
        };
        // Elicitation is nested inside another operation. Without one, the
        // user would have no context for the question.
        let owner = self
            .input
            .owner_of(origin)
            .ok_or_else(|| refused("elicitation is only available while a tool call is running"))?;
        let elicitation = parse_request(params)?;
        let permit = Arc::clone(&self.input.open_questions)
            .try_acquire_owned()
            .map_err(|_| refused(TOO_MANY_OPEN))?;
        if !self.input.admit_prompt() {
            return Err(refused("too many elicitation requests"));
        }
        Ok(Question {
            elicitation,
            owner,
            permit,
        })
    }

    /// Sends an error reply without making the event loop wait for the server.
    fn refuse(self: &Arc<Self>, id: &RequestId, rejection: &Rejection) {
        let Ok(permit) = Arc::clone(&self.input.waiting_refusals).try_acquire_owned() else {
            tracing::debug!(server = %self.server_id, "dropping reply: mcp server does not read");
            return;
        };
        let reply = error_reply(id, rejection.code, &rejection.message);
        let client = Arc::clone(self);
        tokio::spawn(async move {
            client.send_reply(reply).await;
            drop(permit);
        });
    }

    async fn elicit(&self, id: &RequestId, question: Question) {
        let Question {
            elicitation,
            mut owner,
            permit,
        } = question;
        let page = self.input.watch_page(elicitation.elicitation_id.as_ref());
        let kind = elicitation.kind.clone();
        let (tool_name, conversation_id) = (owner.tool_name.clone(), owner.conversation_id);
        let response = tokio::select! {
            response = self.prompt(elicitation, tool_name, conversation_id) => response,
            () = owner.ended() => ElicitationResponse::Cancel,
        };
        self.note_entered_text(&response);
        self.send_reply(result_reply(id, response.to_result(&kind)))
            .await;
        drop(permit);

        // Accepting a link only means that the page was opened. Keep the tool
        // call's deadline paused while the user is busy there.
        let opened_page = matches!(kind, ElicitationKind::Url { .. })
            && matches!(response, ElicitationResponse::Accept { .. });
        if opened_page {
            tokio::select! {
                () = page_completed(page.as_ref()) => {}
                () = owner.ended() => {}
                () = tokio::time::sleep(ELICITATION_TIMEOUT) => {}
            }
        }
    }

    async fn send_reply(&self, reply: Value) {
        let problem = match tokio::time::timeout(REPLY_TIMEOUT, self.transport.respond(reply)).await
        {
            Ok(Ok(())) => return,
            // The body of a refusal may repeat what the user entered.
            Ok(Err(err)) => err.kind_for_log(),
            Err(_) => "timed out".to_owned(),
        };
        tracing::warn!(
            server = %self.server_id,
            problem = %problem,
            "failed to answer mcp elicitation request"
        );
    }
}
