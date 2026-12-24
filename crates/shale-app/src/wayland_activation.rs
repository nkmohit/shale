//! Focuses a window with a Wayland activation token from another process.
//!
//! GPUI uses such a token only for the first window of the process that received it.
//! A launch that was handed over brings its own token, which has to be applied to a
//! window of this process on GPUI's connection to the compositor.

use std::cell::OnceCell;

use gpui_kit::Window;
use raw_window_handle::{
    HandleError, HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
};
use shale_app::ActivationToken;
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy as _, QueueHandle, delegate_noop};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;

/// State of the event queue, which receives nothing that matters here.
struct NoState;

impl Dispatch<WlRegistry, GlobalListContents> for NoState {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(NoState: ignore XdgActivationV1);

/// Access to `xdg_activation_v1` next to GPUI's own.
struct Activator {
    connection: Connection,
    activation: XdgActivationV1,
    /// libwayland keeps a pointer to the queue of every live object, so these must not
    /// go away before the connection does.
    _globals: GlobalList,
    _queue: EventQueue<NoState>,
}

thread_local! {
    /// Created for the first token and never freed: GPUI may close the connection first
    /// when the process exits. `None` if the compositor does not support activation.
    static ACTIVATOR: OnceCell<Option<&'static Activator>> = const { OnceCell::new() };
}

/// Asks the compositor to focus `window`, and returns whether the request was sent.
///
/// The compositor still decides. It refuses a token that is too old, for example.
/// Always `false` on X11.
pub(crate) fn activate_with_token(window: &Window, token: &ActivationToken) -> bool {
    match try_activate(window, token) {
        Ok(sent) => sent,
        Err(err) => {
            tracing::warn!(error = %err, "cannot use the activation token of a launch");
            false
        }
    }
}

fn try_activate(window: &Window, token: &ActivationToken) -> anyhow::Result<bool> {
    let handle_error = |err: HandleError| anyhow::anyhow!("no native window handle: {err}");
    // `Window` has methods of its own with these names.
    let display = HasDisplayHandle::display_handle(window).map_err(handle_error)?;
    let surface = HasWindowHandle::window_handle(window).map_err(handle_error)?;
    let (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(surface)) =
        (display.as_raw(), surface.as_raw())
    else {
        return Ok(false);
    };

    let activator = ACTIVATOR.with(|activator| {
        *activator.get_or_init(|| {
            // SAFETY: GPUI's connection stays open while it has windows, and all users of
            // this backend first need a live window.
            let backend = unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
            match connect(Connection::from_backend(backend)) {
                Ok(activator) => Some(Box::leak(Box::new(activator))),
                Err(err) => {
                    tracing::info!(error = %err, "the compositor does not support activation");
                    None
                }
            }
        })
    });
    let Some(activator) = activator else {
        return Ok(false);
    };
    // SAFETY: `window` is borrowed, so its surface is alive during this function.
    let surface_id =
        unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.surface.as_ptr().cast()) }?;
    let surface = WlSurface::from_id(&activator.connection, surface_id)?;
    activator
        .activation
        .activate(token.as_str().to_owned(), &surface);
    activator.connection.flush()?;
    Ok(true)
}

/// Binds the protocol. Waits for one answer of the compositor, once per process.
fn connect(connection: Connection) -> anyhow::Result<Activator> {
    let (globals, queue) = registry_queue_init::<NoState>(&connection)?;
    let activation = globals.bind(&queue.handle(), 1..=1, ())?;
    Ok(Activator {
        connection,
        activation,
        _globals: globals,
        _queue: queue,
    })
}
