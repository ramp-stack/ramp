pub use maverick_os;
pub use prism;
use ::air::Secret;
use futures::{FutureExt, StreamExt};
use futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use maverick_os::inputs as native;
use maverick_os::{Data, Hardware, LogicalWindow};
use prism::events as event;

pub mod air;
pub mod notifications;
pub mod hardware;
mod native_text;
use native_text::{Action, Selection};
mod shared;
mod player;
pub use player::Player;
mod renderer;
pub use renderer::{Frame, Renderer};

pub struct Ramp<A: prism::Application> {
    prism: prism::Prism,
    air: air::Air,
    notify: maverick_os::Notify,
    sender: UnboundedSender<Action>,
    receiver: UnboundedReceiver<Action>,
    revision: u64,
    native_touch_owns_scroll: bool,
    native_momentum: native_text::Momentum,
    application: std::marker::PhantomData<A>,
}
impl<A: prism::Application> maverick_os::Application for Ramp<A> {
    type Renderer = Renderer;

    fn name() -> String {A::name()}

    fn new(hardware: Hardware, window: LogicalWindow) -> Self {
        let notify = hardware.notifier();
        notify.clear();
        let key = "ramp.air.identity";
        let secret = hardware.get_cache(key).and_then(|data| match data {
            Data::Text(saved) => serde_json::from_str::<Secret>(&saved).ok(),
            _ => None,
        }).filter(|secret| secret.path().is_empty()
            && secret.name().to_string() == secret.public(None).public_key().to_string())
            .unwrap_or_else(|| {
                let secret = Secret::new();
                let saved = serde_json::to_string(&secret).unwrap();
                if let Err(error) = hardware.set_cache(key, &Data::Text(saved)) {
                    log::warn!("Could not save AIR identity: {error}");
                }
                secret
            });
        let window = prism::Window {
            size: window.size, insets: window.insets, is_mobile: window.is_mobile,
        };
        let air = air::Air::new(secret, &hardware);
        let prism = prism::Prism::new::<A, _>(
            hardware::Hardware(hardware), prism::air::Air::new(air.clone()), window,
        );
        let (sender, receiver) = mpsc::unbounded();
        Self {prism, air, notify, sender, receiver, revision: 0, native_touch_owns_scroll: false,
            native_momentum: native_text::Momentum::default(),
            application: std::marker::PhantomData}
    }

    fn on_input(&mut self, input: native::Input) {
        self.drain_native();
        match input {
            native::Input::Notification(header, body) => {
                self.prism.on_event(event::Notification {header, body});
            }
            native::Input::Media(media) => self.prism.on_event(match media {
                native::Media::Play => event::MediaEvent::Play,
                native::Media::Pause => event::MediaEvent::Pause,
                native::Media::Toggle => event::MediaEvent::Toggle,
                native::Media::VolumeUp => event::MediaEvent::VolumeUp,
                native::Media::VolumeDown => event::MediaEvent::VolumeDown,
            }),
            native::Input::Resumed => {
                self.notify.clear();
                self.air.reconnect();
            }
            native::Input::Resized(window) => {
                self.native_momentum.stop();
                self.prism.on_event(event::WindowEvent::Resized(prism::Window {
                    size: window.size, insets: window.insets, is_mobile: window.is_mobile,
                }));
            }
            native::Input::WindowFocused(focused) => {
                if focused {
                    self.notify.clear();
                    self.air.reconnect();
                }
                if !focused {self.native_momentum.stop();}
                self.prism.on_event(event::WindowEvent::Focused(focused));
                if !focused {
                    self.prism.on_event(event::MouseEvent {position: None, state: event::MouseState::Moved});
                }
            }
            native::Input::WindowMoved(x, y) => self.prism.on_event(event::WindowEvent::Moved(x, y)),
            native::Input::DroppedFile(path) => self.prism.on_event(event::FileEvent::Dropped(path)),
            native::Input::HoveredFile(path) => self.prism.on_event(event::FileEvent::Hovered(path)),
            native::Input::HoveredFileCancelled => self.prism.on_event(event::FileEvent::Cancelled),
            native::Input::Device(device, input) => match input {
                native::DeviceInput::Keyboard(key, state, modifiers) => {
                    let key = match key {
                        native::Key::Escape => event::Key::Escape,
                        native::Key::Enter => event::Key::Enter,
                        native::Key::Tab => event::Key::Tab,
                        native::Key::Space => event::Key::Space,
                        native::Key::Up => event::Key::Up,
                        native::Key::Down => event::Key::Down,
                        native::Key::Left => event::Key::Left,
                        native::Key::Right => event::Key::Right,
                        native::Key::Delete => event::Key::Delete,
                        native::Key::Backspace => event::Key::Backspace,
                        native::Key::Home => event::Key::Home,
                        native::Key::End => event::Key::End,
                        native::Key::Shift => event::Key::Shift,
                        native::Key::Control => event::Key::Control,
                        native::Key::Alt => event::Key::Alt,
                        native::Key::SuperMeta => event::Key::SuperMeta,
                        native::Key::CapsLock => event::Key::CapsLock,
                        native::Key::NumLock => event::Key::NumLock,
                        native::Key::ScrollLock => event::Key::ScrollLock,
                        native::Key::Character(character) => event::Key::Character(character.to_string()),
                        key => {log::debug!("Unsupported keyboard key: {key:?}"); return}
                    };
                    let state = match state {
                        native::KeyboardState::Pressed => event::KeyboardState::Pressed,
                        native::KeyboardState::Repeated => event::KeyboardState::Repeated,
                        native::KeyboardState::Released => event::KeyboardState::Released,
                    };
                    let modifiers = event::Modifiers {
                        shift: modifiers.shift, control: modifiers.control,
                        alt: modifiers.alt, supermeta: modifiers.supermeta,
                    };
                    self.action(Action::Keyboard(event::KeyboardEvent {key, state, modifiers}));
                }
                native::DeviceInput::Mouse(position, state) => {
                    if matches!(state, native::MouseState::Pressed(_) | native::MouseState::ZoomStarted)
                        || (device != u64::MAX && matches!(state, native::MouseState::Scroll(..))) {
                        self.native_momentum.stop();
                    }
                    // Maverick uses this device ID for touch and its momentum.
                    // A native text touch bypasses Maverick's touch-start handler,
                    // so old momentum must not scroll or cancel that newer tap.
                    if device == u64::MAX {
                        if matches!(state, native::MouseState::Pressed(_)) {
                            self.native_touch_owns_scroll = false;
                        } else if self.native_touch_owns_scroll && matches!(state,
                            native::MouseState::Scroll(..) | native::MouseState::ScrollMomentum(..)) {
                            return;
                        }
                    }
                    let button = |button| match button {
                        native::MouseButton::Left => event::MouseButton::Left,
                        native::MouseButton::Middle => event::MouseButton::Middle,
                        native::MouseButton::Right => event::MouseButton::Right,
                    };
                    let state = match state {
                        native::MouseState::Pressed(b) => event::MouseState::Pressed(button(b)),
                        native::MouseState::Released(b) => event::MouseState::Released(button(b)),
                        native::MouseState::Moved => event::MouseState::Moved,
                        native::MouseState::Scroll(x, y) => event::MouseState::Scroll(x, y),
                        native::MouseState::ScrollMomentum(x, y) => event::MouseState::ScrollMomentum(x, y),
                        native::MouseState::ZoomStarted => event::MouseState::ZoomStarted,
                        native::MouseState::Zoom(factor) => event::MouseState::Zoom(factor),
                        native::MouseState::ZoomEnded => event::MouseState::ZoomEnded,
                    };
                    self.prism.on_event(event::MouseEvent {position: Some(position), state});
                }
                native::DeviceInput::CursorEntered => {
                    self.prism.on_event(event::CursorEvent {device, entered: true});
                }
                native::DeviceInput::CursorLeft => {
                    self.prism.on_event(event::CursorEvent {device, entered: false});
                    self.prism.on_event(event::MouseEvent {position: None, state: event::MouseState::Moved});
                }
            },
        }
    }

    fn draw(&mut self) -> Frame {
        self.drain_native();
        Frame::new(self.prism.draw(), self.sender.clone(), self.revision)
    }
    async fn changed(&mut self) {
        futures::select_biased! {
            action = self.receiver.next().fuse() => self.action(action.unwrap()),
            _ = self.prism.changed().fuse() => {},
        }
        self.drain_native();
    }

    fn frame(&mut self, now: std::time::Instant) -> bool {
        // A queued touch must stop an older glide before the frame advances it.
        let changed = self.drain_native();
        if let Some(event) = self.native_momentum.advance(now) {
            self.prism.on_event(event);
            true
        } else {changed}
    }

    fn animating(&self) -> bool {self.native_momentum.animating()}
}

impl<A: prism::Application> Ramp<A> {
    fn drain_native(&mut self) -> bool {
        let mut changed = false;
        while let Ok(action) = self.receiver.try_recv() {
            self.action(action);
            changed = true;
        }
        changed
    }

    fn action(&mut self, action: Action) {
        match action {
            Action::SetText {edit, revision} => {
                assert!(edit.text.is_char_boundary(edit.range.start)
                    && edit.text.is_char_boundary(edit.range.end));
                self.prism.on_event(edit);
                self.revision = self.revision.max(revision);
            }
            Action::Selection {id, text, range, revision, focus, layout} => {
                if let Some((text, size)) = layout {
                    self.prism.on_event(Selection::Layout {text, size});
                } else {
                    assert!(text.is_char_boundary(range.start) && text.is_char_boundary(range.end));
                    if let Some(focused) = focus {
                        self.prism.on_event(Selection::Focus {id, focused});
                    }
                    if focus != Some(false) {
                        self.prism.on_event(Selection::Changed {id, text, range});
                    }
                }
                self.revision = self.revision.max(revision);
            }
            Action::Keyboard(event) => self.prism.on_event(event),
            Action::Mouse {event, touch} => {
                if let Some(time) = touch {
                    self.native_touch_owns_scroll = true;
                    self.native_momentum.touch(&event, time);
                } else if matches!(event.state, event::MouseState::Pressed(_) | event::MouseState::Scroll(..)) {
                    self.native_momentum.stop();
                }
                if matches!(event.state, event::MouseState::Pressed(_)) {
                    self.native_touch_owns_scroll = true;
                }
                self.prism.on_event(event);
            }
        }
    }
}

#[macro_export]
macro_rules! run {
    ($app:ty) => {$crate::maverick_os::start!($crate::Ramp<$app>);};
}
