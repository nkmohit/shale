//! Random histories on two and three computers, checked against a model of what
//! each user wrote and had seen.
//!
//! A history mixes writing, editing, renaming, deleting, syncing, backups that
//! are restored as a new file or in place, copied databases, clocks that jump,
//! and files that arrive late, twice, or damaged. In the end all files arrive,
//! and then these must hold on every computer:
//!
//! * all databases are equal,
//! * every text that was neither edited further nor seen by somebody who deleted
//!   its chat is still there,
//! * a chat is gone if everything in it was seen by those who deleted it.

use std::collections::{BTreeSet, HashMap};

use shale_core::{ConversationId, Message, MessageId};

use super::recovery_tests::{
    Dice, an_hour_passes, back_up, restore, restore_in_place, run_clock_ahead,
};
use super::tests::{Rig, chat, enable, insert, snapshot};
use super::*;

/// Histories played by default. Set `SHALE_SYNC_SEEDS` to play more and
/// `SHALE_SYNC_FIRST_SEED` to start with another one.
const SEEDS: u64 = 40;
const STEPS: usize = 45;

/// A text that a user wrote: a message, an edit of one, or a chat title.
struct Text {
    text: String,
    chat: ConversationId,
    is_title: bool,
    author: usize,
    /// Texts this one replaced, directly or not.
    replaced: BTreeSet<usize>,
    published: bool,
    /// Neither sent nor in any database when the history ends.
    gone: bool,
    /// The database of its author was replaced by that of another computer.
    orphaned: bool,
}

struct Deletion {
    chat: ConversationId,
    /// Computers whose database knows it.
    holders: BTreeSet<usize>,
    seen: BTreeSet<usize>,
    published: bool,
    gone: bool,
}

struct Backup {
    device: usize,
    path: PathBuf,
    seen: BTreeSet<usize>,
    deletions: usize,
    unpublished: BTreeSet<usize>,
    files: BTreeSet<PathBuf>,
}

struct World {
    rig: Rig,
    dice: Dice,
    stores: Vec<Option<Store>>,
    /// Texts that were ever visible on each computer.
    seen: Vec<BTreeSet<usize>>,
    /// In the order of their upload, because device ids are random.
    server: Vec<(PathBuf, Vec<u8>)>,
    /// Files that arrived damaged, per computer.
    damaged: BTreeSet<(usize, PathBuf)>,
    texts: Vec<Text>,
    deletions: Vec<Deletion>,
    backups: Vec<Backup>,
    /// Chats that may come back, because the log cannot show that a text in them
    /// was seen: it was unsent when its database was restored in place, or when it
    /// was copied and the copy deleted the chat before sending the text.
    may_return: BTreeSet<ConversationId>,
    copies: usize,
    trace: Vec<String>,
}

impl World {
    fn new(seed: u64) -> Self {
        let mut world = Self {
            rig: Rig::new(),
            dice: Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1),
            stores: Vec::new(),
            seen: Vec::new(),
            server: Vec::new(),
            damaged: BTreeSet::new(),
            texts: Vec::new(),
            deletions: Vec::new(),
            backups: Vec::new(),
            may_return: BTreeSet::new(),
            copies: 0,
            trace: Vec::new(),
        };
        let manifest = Path::new(ROOT_DIR).join(MANIFEST_NAME);
        for device in 0..2 + (seed % 2) as usize {
            let folder = world.folder(device);
            std::fs::create_dir_all(&folder).unwrap();
            if device > 0 {
                std::fs::create_dir(folder.join(ROOT_DIR)).unwrap();
                let from = world.folder(0).join(&manifest);
                std::fs::copy(from, folder.join(&manifest)).unwrap();
            }
            let store = world.rig.plain_device(&format!("device-{device}"));
            enable(&store, &folder);
            store.run_sync(&|| false).unwrap();
            run_clock_ahead(&store, device as i64 * 3);
            world.stores.push(Some(store));
            world.seen.push(BTreeSet::new());
            world.upload(device);
        }
        world
    }

    fn folder(&self, device: usize) -> PathBuf {
        self.rig.root.path().join(format!("copy-{device}"))
    }

    fn store(&self, device: usize) -> &Store {
        self.stores[device].as_ref().unwrap()
    }

    fn files(&self, device: usize) -> BTreeSet<PathBuf> {
        let folder = self.folder(device);
        let mut out = BTreeSet::new();
        for log in std::fs::read_dir(folder.join(ROOT_DIR).join("devices"))
            .into_iter()
            .flatten()
        {
            for file in std::fs::read_dir(log.unwrap().path()).unwrap() {
                let path = file.unwrap().path();
                if !path.to_str().unwrap().contains("conflicted") {
                    out.insert(path.strip_prefix(&folder).unwrap().to_owned());
                }
            }
        }
        out
    }

    fn download(&mut self, device: usize, everything: bool) {
        let folder = self.folder(device);
        for (file, bytes) in &self.server {
            let path = folder.join(file);
            let id = (device, file.clone());
            if path.exists() && !self.damaged.contains(&id) {
                continue;
            }
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            if everything || self.dice.below(3) > 0 {
                std::fs::write(&path, bytes).unwrap();
                self.damaged.remove(&id);
                if self.dice.below(6) == 0 {
                    // The provider delivers the same file once more.
                    let name = path.file_stem().unwrap().to_str().unwrap();
                    let twin = format!("{name} (conflicted copy).shalesync");
                    std::fs::write(path.with_file_name(twin), bytes).unwrap();
                }
            } else if self.dice.below(3) == 0 {
                let mut bad = bytes.clone();
                match self.dice.below(3) {
                    0 => bad.truncate(bytes.len() / 2),
                    1 => bad.clear(),
                    _ => *bad.last_mut().unwrap() ^= 0xff,
                }
                std::fs::write(&path, bad).unwrap();
                self.damaged.insert(id);
            }
        }
    }

    fn upload(&mut self, device: usize) {
        for file in self.files(device) {
            if self.damaged.contains(&(device, file.clone())) {
                continue;
            }
            let bytes = std::fs::read(self.folder(device).join(&file)).unwrap();
            match self.server.iter().find(|(name, _)| *name == file) {
                Some((_, stored)) => assert!(*stored == bytes, "two files have the same name"),
                None => self.server.push((file, bytes)),
            }
        }
    }

    fn sync(&mut self, device: usize) -> SyncReport {
        let sent = self.visible(device);
        let report = self.store(device).run_sync(&|| false).unwrap();
        self.upload(device);
        self.look(device);
        let pending = self.store(device).with_read_conn(pending_files).unwrap();
        if pending.is_empty() {
            for id in &self.seen[device] {
                let text = &mut self.texts[*id];
                text.published |= sent.contains(&text.text);
            }
            for deletion in &mut self.deletions {
                deletion.published |= deletion.holders.contains(&device);
            }
        }
        report
    }

    /// Everything a user of this computer can see now, by text.
    fn visible(&self, device: usize) -> BTreeSet<String> {
        let store = self.store(device);
        let mut out: BTreeSet<String> = store
            .list_sync_conflicts()
            .unwrap()
            .into_iter()
            .map(|conflict| {
                let value: serde_json::Value =
                    serde_json::from_str(&conflict.payload_json).unwrap();
                let text = value.get("content").unwrap_or(&value);
                text.as_str().unwrap_or_default().to_owned()
            })
            .collect();
        for message in self.messages(device) {
            out.insert(message.content);
        }
        for conversation in store.list_conversations().unwrap() {
            out.insert(conversation.title);
        }
        out
    }

    fn messages(&self, device: usize) -> Vec<Message> {
        self.store(device)
            .with_read_conn(|conn| {
                let mut out = Vec::new();
                crate::repo::for_each_message(conn, |message| {
                    out.push(message);
                    Ok(())
                })?;
                out.sort_by(|a: &Message, b| a.content.cmp(&b.content));
                Ok(out)
            })
            .unwrap()
    }

    fn look(&mut self, device: usize) {
        let visible = self.visible(device);
        for (id, text) in self.texts.iter().enumerate() {
            if visible.contains(&text.text) {
                self.seen[device].insert(id);
                self.seen[device].extend(&text.replaced);
            }
        }
    }

    fn write(&mut self, device: usize, chat: ConversationId, text: String, old: Option<&str>) {
        let mut replaced = BTreeSet::new();
        if let Some(id) = self.texts.iter().position(|t| Some(t.text.as_str()) == old) {
            replaced.insert(id);
            replaced.extend(&self.texts[id].replaced);
        }
        self.trace.push(format!("   \"{text}\" in {chat}"));
        self.texts.push(Text {
            is_title: text.starts_with("title"),
            text,
            chat,
            author: device,
            replaced,
            published: false,
            gone: false,
            orphaned: false,
        });
        self.look(device);
    }

    fn step(&mut self, step: usize) {
        let device = self.dice.below(self.stores.len());
        let action = self.dice.below(24);
        self.trace
            .push(format!("{step}: device {device} action {action}"));
        let messages = self.messages(device);
        let target =
            (!messages.is_empty()).then(|| messages[self.dice.below(messages.len())].clone());
        let store = self.stores[device].as_ref().unwrap();
        match (action, target) {
            (0..=2, _) => {
                let (conversation, prompt) = chat(store, &format!("title {step}"));
                self.write(device, conversation.id, conversation.title, None);
                self.write(device, conversation.id, prompt.content, None);
            }
            (3..=6, Some(parent)) => {
                let text = format!("reply {step}");
                let chat = parent.conversation_id;
                insert(store, Message::user(chat, Some(parent.id), text.clone()));
                self.write(device, chat, text, None);
            }
            (7 | 8, Some(message)) => {
                let text = format!("edit {step}");
                store
                    .update_message_content(message.id, &text, None)
                    .unwrap();
                self.write(
                    device,
                    message.conversation_id,
                    text,
                    Some(&message.content),
                );
            }
            (9, Some(message)) => {
                let chat = message.conversation_id;
                let old = store.get_conversation(chat).unwrap().title;
                let text = format!("title {step}");
                store.rename_conversation(chat, &text).unwrap();
                self.write(device, chat, text, Some(&old));
            }
            (10 | 11, Some(message)) => {
                let chat = message.conversation_id;
                store.delete_conversation(chat).unwrap();
                self.trace.push(format!("   deleted {chat}"));
                self.deletions.push(Deletion {
                    chat,
                    holders: BTreeSet::from([device]),
                    seen: self.seen[device].clone(),
                    published: false,
                    gone: false,
                });
            }
            (12, _) => self.back_up(device),
            (13, _) => self.restore(step),
            (14, _) if self.dice.below(2) == 0 => self.replace_by_copy(device),
            (15, _) => an_hour_passes(store),
            (16, _) => run_clock_ahead(store, self.dice.below(9) as i64),
            _ => {
                self.download(device, false);
                self.sync(device);
            }
        }
    }

    fn back_up(&mut self, device: usize) {
        self.copies += 1;
        let path = back_up(
            &self.rig,
            self.store(device),
            &format!("backup-{}", self.copies),
        );
        self.backups.push(Backup {
            device,
            path,
            seen: self.seen[device].clone(),
            deletions: self.deletions.len(),
            unpublished: (0..self.texts.len())
                .filter(|id| self.texts[*id].author == device && !self.texts[*id].published)
                .collect(),
            files: self.files(device),
        });
    }

    /// The database of this computer now holds `seen` and the first `deletions`
    /// ones. What only the old one held is gone.
    fn replace_database(
        &mut self,
        device: usize,
        seen: BTreeSet<usize>,
        deletions: usize,
        in_place: bool,
    ) {
        self.seen[device] = seen;
        for (id, deletion) in self.deletions.iter_mut().enumerate() {
            // A copied database gives up deletions that it had not sent.
            if id >= deletions || !(in_place || deletion.published) {
                deletion.holders.remove(&device);
            }
        }
        for deletion in &mut self.deletions {
            deletion.gone |= !deletion.published && deletion.holders.is_empty();
        }
    }

    fn restore(&mut self, step: usize) {
        if self.backups.is_empty() {
            return;
        }
        let at = self.dice.below(self.backups.len());
        let backup = self.backups.swap_remove(at);
        let device = backup.device;
        self.trace.push(format!("   restores device {device}"));
        let in_place = self.dice.below(2) == 0;
        self.replace_database(device, backup.seen, backup.deletions, in_place);
        let old = self.stores[device].take().unwrap();
        if in_place {
            self.trace.push("   in place".into());
            // The folder is rolled back together with the database.
            for file in self.files(device).difference(&backup.files) {
                std::fs::remove_file(self.folder(device).join(file)).unwrap();
                self.damaged.remove(&(device, file.clone()));
            }
            self.may_return
                .extend(backup.unpublished.iter().map(|id| self.texts[*id].chat));
            self.stores[device] = Some(restore_in_place(&backup.path, old));
        } else {
            if self.dice.below(2) == 0 {
                let folder = self.folder(device).join(ROOT_DIR).join("devices");
                let _ = std::fs::remove_dir_all(folder);
                self.damaged.retain(|(id, _)| *id != device);
            }
            self.stores[device] = Some(restore(&backup.path, &old));
        }
        // A backup of the database that was replaced cannot be told apart from
        // one of the present one.
        self.backups.retain(|other| other.device != device);
        if self.dice.below(2) == 0 {
            // The app is used right away, before it can sync.
            let messages = self.messages(device);
            if !messages.is_empty() {
                let parent = messages[self.dice.below(messages.len())].clone();
                let text = format!("restored {step}");
                let chat = parent.conversation_id;
                insert(
                    self.store(device),
                    Message::user(chat, Some(parent.id), text.clone()),
                );
                self.write(device, chat, text, None);
            }
        }
    }

    /// Copies the database of another computer to this one. Both go on.
    fn replace_by_copy(&mut self, device: usize) {
        let from = (device + 1) % self.stores.len();
        let unsent = self.seen[from]
            .iter()
            .filter(|id| !self.texts[**id].published);
        self.may_return
            .extend(unsent.map(|id| self.texts[*id].chat));
        self.trace.push(format!("   becomes a copy of {from}"));
        self.replace_database(device, self.seen[from].clone(), 0, false);
        for deletion in &mut self.deletions {
            if deletion.published && deletion.holders.contains(&from) {
                deletion.holders.insert(device);
            }
        }
        for text in self.texts.iter_mut().filter(|t| t.author == device) {
            text.orphaned = true;
        }
        self.copies += 1;
        let path = back_up(
            &self.rig,
            self.store(from),
            &format!("backup-{}", self.copies),
        );
        let copy = restore(&path, self.store(from));
        copy.with_conn(|c| {
            let folder = self.folder(device);
            c.execute(
                "UPDATE sync_profile SET folder = ?1",
                [folder.to_str().unwrap()],
            )?;
            Ok(())
        })
        .unwrap();
        self.stores[device] = Some(copy);
        self.backups.retain(|backup| backup.device != device);
    }

    fn finish(&mut self) {
        // What was never sent and is in no database went with the disk that held
        // it, or was deleted before anybody else could see it.
        let visible: Vec<BTreeSet<String>> = (0..self.stores.len())
            .map(|device| self.visible(device))
            .collect();
        for text in &mut self.texts {
            text.gone = !text.published && visible.iter().all(|v| !v.contains(&text.text));
        }
        let mut quiet = 0;
        for round in 0..14 {
            let mut idle = true;
            for device in 0..self.stores.len() {
                self.download(device, true);
                let report = self.sync(device);
                idle &= report.changes_sent + report.changes_received + report.waiting_devices == 0
                    && report.issues.is_empty();
                assert!(
                    round < 13 || idle,
                    "computers do not settle: {report:?} {:?}",
                    self.store(device).with_read_conn(log::missing_files)
                );
            }
            quiet = if idle { quiet + 1 } else { 0 };
            if quiet == 2 {
                break;
            }
        }
    }

    fn check(&self) {
        let expected = snapshot(self.store(0));
        for device in 1..self.stores.len() {
            assert_eq!(snapshot(self.store(device)), expected, "device {device}");
        }
        let texts = || self.texts.iter().enumerate().filter(|(_, text)| !text.gone);
        let is_replaced = |id: usize| texts().any(|(_, text)| text.replaced.contains(&id));
        let is_deleted = |id: usize, chat: ConversationId| {
            self.deletions
                .iter()
                .any(|d| !d.gone && d.chat == chat && d.seen.contains(&id))
        };
        let messages = self.messages(0);
        let contents: BTreeSet<&str> = messages.iter().map(|m| m.content.as_str()).collect();
        let anywhere: BTreeSet<String> = (0..self.stores.len())
            .flat_map(|device| self.visible(device))
            .collect();
        for (id, text) in texts().filter(|(_, text)| !text.is_title) {
            if is_replaced(id) || is_deleted(id, text.chat) {
                continue;
            }
            // The computer that wrote the losing value makes the visible copy.
            // If it is gone, the value is only listed as a conflict.
            assert!(
                contents.contains(text.text.as_str())
                    || (text.orphaned && anywhere.contains(&text.text))
                    || (text.orphaned && !self.store(0).conversation_exists(text.chat).unwrap()),
                "\"{}\" in {} was lost",
                text.text,
                text.chat
            );
        }

        let mut open: HashMap<ConversationId, usize> = HashMap::new();
        for (id, text) in texts() {
            let counts = !is_replaced(id) && !is_deleted(id, text.chat);
            *open.entry(text.chat).or_default() += usize::from(counts);
        }
        let known: BTreeSet<MessageId> = messages
            .iter()
            .filter(|m| self.texts.iter().any(|t| t.text == m.content))
            .map(|m| m.id)
            .collect();
        for deletion in self.deletions.iter().filter(|d| !d.gone) {
            let chat = deletion.chat;
            if open.get(&chat).is_some_and(|open| *open > 0) || self.may_return.contains(&chat) {
                continue;
            }
            // A visible copy is a message of its own, which others may not have
            // seen when they deleted the chat.
            let has_copy = messages
                .iter()
                .filter(|m| m.conversation_id == chat)
                .any(|m| {
                    !known.contains(&m.id)
                        || messages
                            .iter()
                            .any(|other| other.id != m.id && other.parent_id == m.parent_id)
                });
            assert!(
                has_copy || !self.store(0).conversation_exists(chat).unwrap(),
                "{chat} came back"
            );
        }
    }
}

fn play(seed: u64) {
    let mut world = World::new(seed);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        for step in 0..STEPS {
            world.step(step);
        }
        world.finish();
        world.check();
    }));
    if outcome.is_err() {
        panic!("seed {seed} failed after:\n{}", world.trace.join("\n"));
    }
}

#[test]
fn random_histories_lose_nothing_and_bring_nothing_back() {
    let seeds = std::env::var("SHALE_SYNC_SEEDS")
        .ok()
        .and_then(|seeds| seeds.parse().ok())
        .unwrap_or(SEEDS);
    let first = std::env::var("SHALE_SYNC_FIRST_SEED")
        .ok()
        .and_then(|seed| seed.parse().ok())
        .unwrap_or(1);
    for seed in first..first + seeds {
        play(seed);
    }
}
