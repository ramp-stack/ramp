//! Native text mirrors follow Prism's drawing snapshots. Native callbacks queue owned actions;
//! Prism owns the text. iOS renders editable glyphs, selection and scrolling together in UIKit.

use prism::Context;
use prism::drawable::Text;
use prism::events::{ChildEvent, DynEvent, Event, KeyboardEvent, MouseEvent, OnEvent, on_event};
use uuid::Uuid;

use std::ops::Range;
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use prism::events::{MouseButton, MouseState};

#[cfg(target_os = "ios")]
mod ios;
#[cfg(target_os = "ios")]
pub use ios::NativeText;
#[cfg(target_os = "android")]
mod android;
#[cfg(target_os = "android")]
pub use android::NativeText;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::NativeText;
#[cfg(not(any(target_os = "ios", target_os = "android", target_os = "macos")))]
mod desktop;
#[cfg(not(any(target_os = "ios", target_os = "android", target_os = "macos")))]
pub use desktop::NativeText;

pub enum Action {
    SetText {edit: SetText, revision: u64},
    Selection {
        id: Uuid, text: String, range: Range<usize>, revision: u64, focus: Option<bool>,
        layout: Option<(prism::drawable::text::Text, (f32, f32))>,
    },
    Keyboard(KeyboardEvent),
    Mouse {event: MouseEvent, touch: Option<Instant>},
}

impl Action {
    pub fn is_paste_link(text: &str) -> bool {
        let text = text.trim();
        (text.starts_with("https://") || text.starts_with("http://"))
            && !text.chars().any(char::is_whitespace)
    }

    /// Route images and standalone links through the UI so composers can interpret attachments.
    pub fn paste() -> Self {
        Self::Keyboard(KeyboardEvent {
            key: prism::events::Key::Character("v".into()),
            state: prism::events::KeyboardState::Pressed,
            modifiers: prism::events::Modifiers {supermeta: true, ..Default::default()},
        })
    }

    pub fn mouse(event: MouseEvent, touch: bool) -> Self {
        Self::Mouse {event, touch: touch.then(Instant::now)}
    }
}

/// Native text views deliver touches outside Maverick's touch/momentum path.
/// Timestamp them before queuing so a busy UI does not inflate fling velocity.
#[derive(Default)]
pub struct Momentum {
    samples: VecDeque<(Instant, (f32, f32))>,
    origin: (f32, f32),
    position: (f32, f32),
    dragged: bool,
    velocity: (f32, f32),
    updated: Option<Instant>,
}

impl Momentum {
    pub fn stop(&mut self) {*self = Self::default();}

    pub fn touch(&mut self, event: &MouseEvent, time: Instant) {
        let Some(position) = event.position else {self.stop(); return};
        match event.state {
            MouseState::Pressed(MouseButton::Left) | MouseState::ScrollStarted => {
                self.stop();
                self.origin = position;
                self.sample(position, time);
            }
            MouseState::Scroll(..) if !self.samples.is_empty() => {
                self.dragged |= (position.0 - self.origin.0).hypot(position.1 - self.origin.1) > 8.0;
                self.sample(position, time);
            }
            MouseState::Released(MouseButton::Left) | MouseState::ScrollEnded if !self.samples.is_empty() => {
                self.sample(position, time);
                let (first_time, first) = self.samples.front().copied().unwrap();
                let elapsed = time.saturating_duration_since(first_time).as_secs_f32();
                if self.dragged && elapsed >= 0.008 {
                    let velocity = ((first.0 - position.0) / elapsed, (first.1 - position.1) / elapsed);
                    let speed = velocity.0.hypot(velocity.1);
                    if speed.is_finite() && speed >= 30.0 {
                        let scale = (8000.0 / speed).min(1.0);
                        self.velocity = (velocity.0 * scale, velocity.1 * scale);
                        self.updated = Some(time);
                    }
                }
                self.samples.clear();
            }
            _ => {}
        }
    }

    fn sample(&mut self, position: (f32, f32), time: Instant) {
        self.position = position;
        self.samples.push_back((time, position));
        while self.samples.len() > 1 && time.saturating_duration_since(self.samples.front().unwrap().0)
            > Duration::from_millis(100) {self.samples.pop_front();}
    }

    pub fn animating(&self) -> bool {self.updated.is_some()}

    pub fn advance(&mut self, now: Instant) -> Option<MouseEvent> {
        let elapsed = now.checked_duration_since(self.updated?)?.as_secs_f32();
        if elapsed == 0.0 {return None;}
        // Do not jump after a suspended or stalled frame.
        if elapsed > 0.25 {self.stop(); return None;}
        // Match Maverick's exponential touch deceleration, integrating over
        // elapsed time so distance is independent of rendering frame rate.
        let damping = 2.0;
        let remaining = (self.velocity.0.hypot(self.velocity.1) / 5.0).ln() / damping;
        let decay = (-damping * elapsed.min(remaining)).exp();
        let distance = (1.0 - decay) / damping;
        let delta = (self.velocity.0 * distance, self.velocity.1 * distance);
        self.velocity = (self.velocity.0 * decay, self.velocity.1 * decay);
        self.updated = (elapsed < remaining).then_some(now);
        Some(MouseEvent {position: Some(self.position), state: MouseState::Scroll(delta.0, delta.1)})
    }
}

#[derive(Clone, Debug)]
pub struct SetText {
    pub id: Uuid,
    pub text: String,
    /// UTF-8 byte offsets, converted by the native adapter before queuing the event.
    pub range: Range<usize>,
}
impl Event for SetText {
    fn pass(&self, _ctx: &mut Context, children: &mut [ChildEvent<'_, Self>]) {
        for child in children {*child.event = Some(self.clone());}
    }
}

#[derive(Clone, Debug)]
pub enum Selection {
    Changed {id: Uuid, text: String, range: Range<usize>},
    Focus {id: Uuid, focused: bool},
    Layout {text: prism::drawable::text::Text, size: (f32, f32)},
}
impl Event for Selection {
    fn pass(&self, _ctx: &mut Context, children: &mut [ChildEvent<'_, Self>]) {
        for child in children {*child.event = Some(self.clone());}
    }
}

#[on_event]
impl OnEvent<SetText> for Text {
    fn on(&mut self, _ctx: &mut Context, event: SetText) -> Vec<Box<dyn DynEvent>> {
        if self.id != event.id {return vec![Box::new(event)]}
        let value: String = self.spans.iter().map(|span| span.text.as_str()).collect();
        if value != event.text {
            let start: usize = value.chars().zip(event.text.chars())
                .take_while(|(old, new)| old == new).map(|(c, _)| c.len_utf8()).sum();
            let suffix: usize = value[start..].chars().rev().zip(event.text[start..].chars().rev())
                .take_while(|(old, new)| old == new).map(|(c, _)| c.len_utf8()).sum();
            let range = start..value.len() - suffix;
            let mut offset = 0;
            for span in &mut self.spans {
                let end = offset + span.text.len();
                let from = range.start.max(offset);
                let to = range.end.min(end);
                if from < to {span.text.replace_range(from - offset..to - offset, "");}
                offset = end;
            }
            let mut offset = start;
            let span = self.spans.iter_mut().find(|span| {
                if offset <= span.text.len() {true} else {offset -= span.text.len(); false}
            }).unwrap();
            span.text.insert_str(offset, &event.text[start..event.text.len() - suffix]);
        }
        self.cursor = Some(event.range.end);
        self.anchor = (event.range.start != event.range.end).then_some(event.range.start);
        vec![]
    }
}

#[on_event]
impl OnEvent<Selection> for Text {
    fn on(&mut self, _ctx: &mut Context, event: Selection) -> Vec<Box<dyn DynEvent>> {
        match event {
            Selection::Changed {id, text, range} if self.id == id => {
                if self.spans.iter().flat_map(|span| span.text.chars()).eq(text.chars()) {
                    self.cursor = Some(range.end);
                    self.anchor = (range.start != range.end).then_some(range.start);
                }
            }
            Selection::Focus {id, focused} if self.id == id => {self.focused = focused;}
            Selection::Layout {text, size} if self.id == text.id => {
                if self.spans == text.spans && self.width == text.width
                    && self.align == text.align && self.max_lines == text.max_lines {
                    self.set_native_size(size);
                }
            }
            event => return vec![Box::new(event)],
        }
        vec![]
    }
}
