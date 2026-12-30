use futures::channel::mpsc::UnboundedSender;
use maverick_os::Window;
use objc2::{define_class, msg_send, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2_core_foundation::{CGAffineTransform, CFData, CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGDataProvider, CGFont, CGRectContainsPoint};
use objc2_core_text::CTFont;
use objc2_foundation::{
    NSArray, NSDictionary, NSMutableAttributedString, NSNumber, NSObjectProtocol, NSRange, NSSet, NSString,
};
use objc2_ui_kit::{
    NSFontAttributeName, NSForegroundColorAttributeName, NSKernAttributeName,
    NSParagraphStyleAttributeName, NSLineBreakMode, NSMutableParagraphStyle, NSTextAlignment,
    NSWritingDirection, NSTextContainer, UIColor, UIEdgeInsets, UIEvent, UIFont,
    UIEditMenuConfiguration, UIEditMenuInteraction, UIGestureRecognizer, UIGestureRecognizerDelegate,
    UIGestureRecognizerState, UILongPressGestureRecognizer, UIPanGestureRecognizer, UITapGestureRecognizer,
    UIMenuAutoFill, UIMenuBuilder,
    UIScrollView, UIScrollViewContentInsetAdjustmentBehavior, UIScrollViewDelegate, UITextAutocorrectionType,
    UITextInput, UITextInteraction, UITextRange, UITextSelectionDisplayInteraction, UITextSelectionRect,
    UITextSpellCheckingType, UITextView, UITextViewDelegate, UITouch, UIView, UIPasteboard,
};
use prism::drawable::{Instruction, Item};
use prism::drawable::text::{Align, Text};
use prism::events::{Key, KeyboardEvent, KeyboardState, Modifiers, MouseButton, MouseEvent, MouseState};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use uuid::Uuid;

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::time::Instant;

use super::{Action, SetText};

pub struct NativeText {
    parent: Retained<UIView>,
    views: HashMap<Uuid, Retained<TextView>>,
    fonts: HashMap<usize, CFRetained<CGFont>>,
    sender: UnboundedSender<Action>,
    sequence: Rc<Cell<u64>>,
}
impl NativeText {
    pub fn new(window: &Window, sender: UnboundedSender<Action>, revision: u64) -> Self {
        MainThreadMarker::new().unwrap();
        let RawWindowHandle::UiKit(handle) = window.window_handle().unwrap().as_raw() else {
            unreachable!()
        };
        let parent = unsafe {handle.ui_view.cast::<UIView>().as_ref()}.retain();
        Self {
            parent, views: HashMap::new(), fonts: HashMap::new(), sender,
            sequence: Rc::new(Cell::new(revision)),
        }
    }

    pub fn update(&mut self, mut instructions: Vec<Instruction>, revision: u64) -> Vec<Instruction> {
        let mut seen = HashSet::new();
        let focused = instructions.iter().find_map(|instruction| match &instruction.item {
            Item::Text(text) if text.focused => Some(text.id),
            _ => None,
        });
        let editing = instructions.iter().find(|instruction| matches!(
            &instruction.item, Item::Text(text) if text.focused && text.cursor.is_some()
        ));
        // Transfer the native responder before disabling or resigning the old
        // editor. Drawing order stays unchanged; only native reconciliation is
        // reordered so a field switch never temporarily leaves no active input.
        for instruction in editing.into_iter().chain(&instructions) {
            let Item::Text(text) = &instruction.item else {continue};
            if !seen.insert(text.id) {continue}
            // An older frame must not move, hide or replace an editor whose
            // native focus/selection update the app has not consumed yet.
            if self.views.get(&text.id).is_some_and(|view| view.ivars().revision.get() > revision) {
                continue;
            }
            if let Some(view) = self.views.get(&text.id)
                && view.isEditable() != text.cursor.is_some()
            {
                self.views.remove(&text.id).unwrap().detach();
            }
            let view = self.views.entry(text.id).or_insert_with(|| {
                TextView::new(&self.parent, text, self.sender.clone(), self.sequence.clone())
            });
            view.ivars().applying.set(true);
            let container = view.superview().unwrap().downcast::<ContainerView>().unwrap();
            let (x, y, width, height) = instruction.bound;
            let size = text.size();
            let text_width = text.width.unwrap_or(size.0).max(1.0);
            let text_height = size.1.max(1.0);
            if let Some(cursor) = text.cursor {
                let (vx, vy, vw, vh) = text.viewport.unwrap_or((0.0, 0.0, text_width, text_height));
                let origin = (instruction.offset.0 + vx, instruction.offset.1 + vy);
                let left = x.max(origin.0);
                let top = y.max(origin.1);
                let right = (x + width).min(origin.0 + vw);
                let bottom = (y + height).min(origin.1 + vh);
                // Keep the editor viewport fixed; ancestor clipping must not reflow its text.
                let bounds = self.parent.bounds();
                let clip_left = if left <= origin.0 {bounds.min().x} else {left as f64};
                let clip_top = if top <= origin.1 {bounds.min().y} else {top as f64};
                let clip_right = if right >= origin.0 + vw {bounds.max().x} else {right as f64};
                let clip_bottom = if bottom >= origin.1 + vh {bounds.max().y} else {bottom as f64};
                container.setFrame(CGRect::new(
                    CGPoint::new(clip_left, clip_top),
                    CGSize::new((clip_right - clip_left).max(0.0), (clip_bottom - clip_top).max(0.0)),
                ));
                container.ivars().set(CGRect::new(
                    CGPoint::new(left as f64 - clip_left, top as f64 - clip_top),
                    CGSize::new((right - left).max(0.0) as f64, (bottom - top).max(0.0) as f64),
                ));
                container.setHidden((right <= left || bottom <= top) && !view.scrolling_page());
                let frame = CGRect::new(
                    CGPoint::new(origin.0 as f64 - clip_left, origin.1 as f64 - clip_top),
                    CGSize::new(vw.max(1.0) as f64, vh.max(1.0) as f64),
                );
                if view.frame() != frame {view.setFrame(frame);}
                view.ivars().selection_width.set(vw as f64);
                view.synchronize(text, &mut self.fonts, revision);
                if view.ivars().revision.get() <= revision
                    && text.native_size().is_none_or(|size| size.0 != vw)
                {
                    let measured = view.sizeThatFits(CGSize::new(vw.max(1.0) as f64, f64::MAX));
                    let measured = (vw, measured.height as f32);
                    if text.native_size() != Some(measured) {
                        let anchor = text.anchor.unwrap_or(cursor);
                        let _ = self.sender.unbounded_send(Action::Selection {
                            id: text.id, text: text.spans.iter().map(|span| span.text.as_str()).collect(),
                            range: cursor.min(anchor)..cursor.max(anchor), revision, focus: None,
                            layout: Some((text.clone(), measured)),
                        });
                    }
                }
                continue;
            }
            // Selected newlines must fit compact labels without changing native text wrapping.
            view.ivars().selection_width.set(size.0 as f64);
            let left = x.max(instruction.offset.0);
            let top = y.max(instruction.offset.1);
            let width = (x + width).min(instruction.offset.0 + text_width) - left;
            let height = (y + height).min(instruction.offset.1 + text_height) - top;
            let bounds = self.parent.bounds();
            // Only actual clipping edges constrain selection decorations; leaf edges do not.
            let clip_left = if x <= instruction.offset.0 {bounds.min().x} else {left as f64};
            let clip_top = if y <= instruction.offset.1 {bounds.min().y} else {top as f64};
            let clip_right = if x + instruction.bound.2 >= instruction.offset.0 + size.0 {
                bounds.max().x
            } else {(left + width) as f64};
            let clip_bottom = if y + instruction.bound.3 >= instruction.offset.1 + size.1 {
                bounds.max().y
            } else {(top + height) as f64};
            container.setFrame(CGRect::new(
                CGPoint::new(clip_left, clip_top),
                CGSize::new((clip_right - clip_left).max(0.0), (clip_bottom - clip_top).max(0.0)),
            ));
            container.ivars().set(CGRect::new(
                CGPoint::new(left as f64 - clip_left, top as f64 - clip_top),
                CGSize::new(width.max(0.0) as f64, height.max(0.0) as f64),
            ));
            container.setHidden(width <= 0.0 || height <= 0.0);
            view.setFrame(CGRect::new(
                CGPoint::new(
                    instruction.offset.0 as f64 - clip_left, instruction.offset.1 as f64 - clip_top,
                ),
                CGSize::new(text_width as f64, text_height as f64),
            ));
            view.synchronize(text, &mut self.fonts, revision);
        }
        self.views.retain(|id, view| {
            if seen.contains(id) {return true}
            // A stale clipped frame can omit the newly focused editor entirely.
            // Reconsider removal once its pending native update is acknowledged.
            if view.ivars().revision.get() > revision {return true}
            if view.scrolling_page() {
                // Keep the original UIKit touch target alive until its page pan ends.
                let container = view.superview().unwrap().downcast::<ContainerView>().unwrap();
                container.ivars().set(CGRect::ZERO);
                container.setFrame(CGRect::new(container.frame().origin, CGSize::ZERO));
                container.setHidden(false);
                return true;
            }
            if view.ivars().snapshot.borrow().as_ref().is_some_and(|text| text.focused)
                && focused.is_none() && view.isFirstResponder() {
                view.superview().unwrap().setHidden(true);
                return true
            }
            view.detach();
            false
        });
        instructions.retain(|instruction| !matches!(&instruction.item, Item::Text(text)
            if self.views.get(&text.id).is_some_and(|view| view.isEditable())));
        instructions
    }
}
impl Drop for NativeText {
    fn drop(&mut self) {
        for view in self.views.values() {view.detach();}
    }
}

define_class!(
    #[unsafe(super(UITextSelectionRect))]
    #[thread_kind = MainThreadOnly]
    #[ivars = (Retained<UITextSelectionRect>, CGRect)]
    struct SelectionRect;

    unsafe impl NSObjectProtocol for SelectionRect {}

    impl SelectionRect {
        #[unsafe(method(rect))]
        fn rect(&self) -> CGRect {self.ivars().1}

        #[unsafe(method(writingDirection))]
        fn writing_direction(&self) -> NSWritingDirection {self.ivars().0.writingDirection()}

        #[unsafe(method(containsStart))]
        fn contains_start(&self) -> bool {self.ivars().0.containsStart()}

        #[unsafe(method(containsEnd))]
        fn contains_end(&self) -> bool {self.ivars().0.containsEnd()}

        #[unsafe(method(isVertical))]
        fn is_vertical(&self) -> bool {self.ivars().0.isVertical()}

        #[unsafe(method(transform))]
        fn transform(&self) -> CGAffineTransform {self.ivars().0.transform()}
    }
);

impl SelectionRect {
    fn new(rectangle: Retained<UITextSelectionRect>, width: f64) -> Retained<Self> {
        let mut rect = rectangle.rect();
        let right = rect.max().x.clamp(0.0, width);
        rect.origin.x = rect.origin.x.clamp(0.0, width);
        rect.size.width = (right - rect.origin.x).max(0.0);
        let rectangle = Self::alloc(rectangle.mtm()).set_ivars((rectangle, rect));
        unsafe {msg_send![super(rectangle), init]}
    }
}

struct TextState {
    id: Uuid,
    sequence: Rc<Cell<u64>>,
    revision: Cell<u64>,
    snapshot: RefCell<Option<Text>>,
    selection_width: Cell<f64>,
    sender: UnboundedSender<Action>,
    active: Cell<bool>,
    applying: Cell<bool>,
    composing: Cell<bool>,
    native_action: Cell<bool>,
    touch: Cell<Option<(f32, f32)>>,
    blank_press: OnceCell<Retained<UILongPressGestureRecognizer>>,
}

define_class!(
    #[unsafe(super(UITextView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = TextState]
    struct TextView;

    unsafe impl NSObjectProtocol for TextView {}
    unsafe impl UIScrollViewDelegate for TextView {
        #[unsafe(method(scrollViewDidScroll:))]
        fn scrolled(&self, _view: &UIScrollView) {
            if !self.isEditable() {return;}
            let offset = self.contentOffset();
            let size = self.contentSize();
            let bounds = self.bounds().size;
            let target = if self.scrolling_page() {
                CGPoint::ZERO
            } else {
                CGPoint::new(
                    offset.x.clamp(0.0, (size.width - bounds.width).max(0.0)),
                    offset.y.clamp(0.0, (size.height - bounds.height).max(0.0)),
                )
            };
            if offset != target {self.setContentOffset(target);}
        }
    }
    unsafe impl UIGestureRecognizerDelegate for TextView {
        #[unsafe(method(gestureRecognizer:shouldReceiveTouch:))]
        fn receive_touch(&self, gesture: &UIGestureRecognizer, touch: &UITouch) -> bool {
            // UIKit's own scrolling and selection gestures use this delegate too.
            if self.ivars().blank_press.get().is_none_or(|press| {
                !std::ptr::eq(Retained::as_ptr(press).cast::<UIGestureRecognizer>(), gesture)
            }) {
                return unsafe {msg_send![super(self), gestureRecognizer: gesture, shouldReceiveTouch: touch]};
            }
            let point = touch.locationInView(Some(self));
            self.ready() && !self.isEditable()
                && !self.selection_handle(point) && self.blank_line(point).is_some()
        }
    }
    unsafe impl UITextViewDelegate for TextView {
        #[unsafe(method(textViewShouldBeginEditing:))]
        fn should_begin_editing(&self, _view: &UITextView) -> bool {
            self.ivars().active.get() && self.isEditable()
        }

        #[unsafe(method(textViewDidChange:))]
        fn changed(&self, _view: &UITextView) {self.send_text();}

        #[unsafe(method(textViewDidChangeSelection:))]
        fn selection_changed(&self, _view: &UITextView) {
            if self.ready() && self.markedTextRange().is_none() {self.send_selection(None);}
        }

        #[unsafe(method(textViewDidBeginEditing:))]
        fn began_editing(&self, _view: &UITextView) {
            if self.ready() {self.send_selection(Some(true));}
        }

        #[unsafe(method(textViewDidEndEditing:))]
        fn ended_editing(&self, _view: &UITextView) {
            if self.ready() {self.send_selection(Some(false));}
        }
    }

    impl TextView {
        #[unsafe(method(editorPan:))]
        fn editor_pan(&self, gesture: &UIPanGestureRecognizer) {
            if !self.ready() || !self.isEditable() {return;}
            let Some(parent) = self.superview().and_then(|container| container.superview()) else {return};
            let point = gesture.locationInView(Some(&parent));
            let position = (point.x as f32, point.y as f32);
            match gesture.state() {
                UIGestureRecognizerState::Began => {
                    // UIKit has chosen a scroll rather than text selection. Only a
                    // field without overflow passes that scroll to the surrounding page.
                    if self.contentSize().height > self.bounds().size.height + 0.5 {return;}
                    let translation = gesture.translationInView(Some(&parent));
                    let origin = (position.0 - translation.x as f32, position.1 - translation.y as f32);
                    self.ivars().touch.set(Some(position));
                    self.send_pan(Some(origin), MouseState::ScrollStarted);
                    self.send_pan(Some(position), MouseState::Scroll(origin.0 - position.0, origin.1 - position.1));
                }
                UIGestureRecognizerState::Changed => {
                    if let Some(previous) = self.ivars().touch.get() {
                        self.ivars().touch.set(Some(position));
                        self.send_pan(Some(position), MouseState::Scroll(previous.0 - position.0, previous.1 - position.1));
                    }
                }
                UIGestureRecognizerState::Ended => {
                    if self.ivars().touch.take().is_some() {
                        self.send_pan(Some(position), MouseState::ScrollEnded);
                    }
                }
                UIGestureRecognizerState::Cancelled | UIGestureRecognizerState::Failed
                    if self.ivars().touch.take().is_some() => {
                        self.send_pan(None, MouseState::ScrollEnded);
                    }
                _ => {}
            }
        }

        #[unsafe(method(canPerformAction:withSender:))]
        fn can_perform_action(&self, action: Sel, sender: Option<&AnyObject>) -> bool {
            // Inspect types, not image contents, while UIKit builds the menu.
            if action == objc2::sel!(paste:) && self.can_paste_photo() {true}
            else {unsafe {msg_send![super(self), canPerformAction: action, withSender: sender]}}
        }

        #[unsafe(method(buildMenuWithBuilder:))]
        fn build_menu(&self, builder: &ProtocolObject<dyn UIMenuBuilder>) {
            let _: () = unsafe {msg_send![super(self), buildMenuWithBuilder: builder]};
            if !self.isEditable() && objc2::available!(ios = 17.0) {
                unsafe {builder.removeMenuForIdentifier(UIMenuAutoFill);}
            }
        }

        #[unsafe(method(blankLinePress:))]
        fn blank_press(&self, gesture: &UILongPressGestureRecognizer) {
            if !self.ready() || self.isEditable() {return}
            let state = gesture.state();
            if !matches!(state, UIGestureRecognizerState::Began | UIGestureRecognizerState::Ended) {
                return
            }
            let point = gesture.locationInView(Some(self));
            let Some(range) = self.blank_line(point) else {return};
            self.ivars().touch.set(None);
            self.becomeFirstResponder();
            self.select(range);
            if state != UIGestureRecognizerState::Ended {return}
            // UIKit's text-owned menu only accepts its internal configurations.
            let menu = self.interactions().into_iter().find_map(|interaction| {
                interaction.downcast::<UIEditMenuInteraction>().ok()
                    .filter(|menu| menu.delegate().is_none())
            }).unwrap_or_else(|| {
                let menu = UIEditMenuInteraction::initWithDelegate(
                    UIEditMenuInteraction::alloc(self.mtm()), None,
                );
                self.addInteraction(ProtocolObject::from_ref(&*menu));
                menu
            });
            let configuration = unsafe {
                UIEditMenuConfiguration::configurationWithIdentifier_sourcePoint(
                    None, point, self.mtm(),
                )
            };
            menu.presentEditMenuWithConfiguration(&configuration);
        }

        #[unsafe(method_id(selectionRectsForRange:))]
        fn selection_rects(&self, range: &UITextRange) -> Retained<NSArray<UITextSelectionRect>> {
            let rectangles: Retained<NSArray<UITextSelectionRect>> = unsafe {
                msg_send![super(self), selectionRectsForRange: range]
            };
            rectangles.into_iter().map(|rectangle| {
                SelectionRect::new(rectangle, self.ivars().selection_width.get()).into_super()
            }).collect()
        }

        #[unsafe(method(autocorrectionType))]
        fn autocorrection_type(&self) -> UITextAutocorrectionType {UITextAutocorrectionType::Yes}

        #[unsafe(method(spellCheckingType))]
        fn spell_checking_type(&self) -> UITextSpellCheckingType {UITextSpellCheckingType::Yes}

        #[unsafe(method(insertText:))]
        fn insert(&self, text: &NSString) {
            if self.ivars().native_action.get() || self.ivars().applying.get() {
                let _: () = unsafe {msg_send![super(self), insertText: text]};
                return
            }
            let composing = self.ivars().composing.get() || self.markedTextRange().is_some();
            let command = match text.to_string().as_str() {
                "\n" | "\r" | "\r\n" => Some(Key::Enter), "\t" => Some(Key::Tab), _ => None,
            };
            if !composing && let Some(command) = command {
                self.send_selection(None);
                self.send_key(command);
                return
            }
            self.ivars().applying.set(true);
            let _: () = unsafe {msg_send![super(self), insertText: text]};
            self.ivars().applying.set(false);
            self.ivars().composing.set(self.markedTextRange().is_some());
            self.send_text();
        }

        #[unsafe(method(deleteBackward))]
        fn delete(&self) {
            if self.ivars().native_action.get() || self.ivars().applying.get() {
                let _: () = unsafe {msg_send![super(self), deleteBackward]};
                return
            }
            self.ivars().applying.set(true);
            let _: () = unsafe {msg_send![super(self), deleteBackward]};
            self.ivars().applying.set(false);
            self.ivars().composing.set(self.markedTextRange().is_some());
            self.send_text();
        }

        #[unsafe(method(setMarkedText:selectedRange:))]
        fn mark(&self, text: Option<&NSString>, range: NSRange) {
            self.ivars().composing.set(true);
            let applying = self.ivars().applying.replace(true);
            let _: () = unsafe {msg_send![super(self), setMarkedText: text, selectedRange: range]};
            self.ivars().applying.set(applying);
            self.send_text();
        }

        #[unsafe(method(unmarkText))]
        fn unmark(&self) {
            let applying = self.ivars().applying.replace(true);
            let _: () = unsafe {msg_send![super(self), unmarkText]};
            self.ivars().applying.set(applying);
            if self.ivars().composing.replace(false) && self.ready() {self.send_text();}
        }

        #[unsafe(method(cut:))]
        fn cut(&self, sender: Option<&AnyObject>) {
            self.ivars().native_action.set(true);
            self.ivars().applying.set(true);
            let _: () = unsafe {msg_send![super(self), cut: sender]};
            self.ivars().applying.set(false);
            self.ivars().native_action.set(false);
            self.send_text();
        }

        #[unsafe(method(paste:))]
        fn paste(&self, sender: Option<&AnyObject>) {
            if self.can_paste_photo() || (self.ready() && self.isEditable()
                && unsafe {UIPasteboard::generalPasteboard().string()}.is_some_and(|text| Action::is_paste_link(&text.to_string()))) {
                self.send_selection(None);
                let _ = self.ivars().sender.unbounded_send(Action::paste());
                return;
            }
            self.ivars().native_action.set(true);
            self.ivars().applying.set(true);
            let _: () = unsafe {msg_send![super(self), paste: sender]};
            self.ivars().applying.set(false);
            self.ivars().native_action.set(false);
            self.send_text();
        }

        #[unsafe(method(touchesBegan:withEvent:))]
        fn touches_began(&self, touches: &NSSet<UITouch>, event: Option<&UIEvent>) {
            if self.isEditable() {
                self.ivars().touch.set(None);
                let _ = self.ivars().sender.unbounded_send(Action::mouse(MouseEvent {
                    position: None, state: MouseState::Released(MouseButton::Left),
                }, true));
                let _: () = unsafe {msg_send![super(self), touchesBegan: touches, withEvent: event]};
                return;
            }
            self.allow_tap_delivery();
            let point = touches.anyObject().map(|touch| touch.locationInView(Some(self)));
            let handle = point.is_some_and(|point| self.selection_handle(point));
            self.ivars().touch.set(None);
            if !handle && let Some(position) = self.position(touches) {
                self.ivars().touch.set(Some(position));
                self.send_mouse(position, MouseState::Pressed(MouseButton::Left));
                if !self.isEditable() && let Some(point) = point
                    && let Some(range) = self.blank_line(point) {
                    self.becomeFirstResponder();
                    self.select(range);
                }
            }
            let _: () = unsafe {msg_send![super(self), touchesBegan: touches, withEvent: event]};
        }

        #[unsafe(method(touchesMoved:withEvent:))]
        fn touches_moved(&self, touches: &NSSet<UITouch>, event: Option<&UIEvent>) {
            if !self.isEditable() && let Some(position) = self.position(touches)
                && let Some(previous) = self.ivars().touch.get() {
                self.ivars().touch.set(Some(position));
                self.send_mouse(position, MouseState::Scroll(
                    previous.0 - position.0, previous.1 - position.1,
                ));
            }
            let _: () = unsafe {msg_send![super(self), touchesMoved: touches, withEvent: event]};
        }

        #[unsafe(method(touchesEnded:withEvent:))]
        fn touches_ended(&self, touches: &NSSet<UITouch>, event: Option<&UIEvent>) {
            if !self.isEditable() && let Some(previous) = self.ivars().touch.take() {
                self.send_mouse(self.position(touches).unwrap_or(previous), MouseState::Released(MouseButton::Left));
            }
            let _: () = unsafe {msg_send![super(self), touchesEnded: touches, withEvent: event]};
        }

        #[unsafe(method(touchesCancelled:withEvent:))]
        fn touches_cancelled(&self, touches: &NSSet<UITouch>, event: Option<&UIEvent>) {
            if !self.isEditable() && self.ivars().touch.take().is_some() && self.ready() {
                // Cancellation must end the gesture without committing a tap.
                let _ = self.ivars().sender.unbounded_send(Action::mouse(MouseEvent {
                    position: None, state: MouseState::Released(MouseButton::Left),
                }, true));
            }
            let _: () = unsafe {msg_send![super(self), touchesCancelled: touches, withEvent: event]};
        }
    }
);

impl TextView {
    pub fn scrolling_page(&self) -> bool {
        self.isEditable() && self.ivars().touch.get().is_some()
    }

    fn can_paste_photo(&self) -> bool {
        self.ready() && self.isEditable() && unsafe {UIPasteboard::generalPasteboard().hasImages()}
    }

    fn new(parent: &UIView, text: &Text, sender: UnboundedSender<Action>, sequence: Rc<Cell<u64>>) -> Retained<Self> {
        let mtm = MainThreadMarker::new().unwrap();
        let container = ContainerView::new(mtm);
        container.setClipsToBounds(true);
        container.setOpaque(false);
        parent.addSubview(&container);
        let view = Self::alloc(mtm).set_ivars(TextState {
            id: text.id, sequence, revision: Cell::new(0), snapshot: RefCell::new(None),
            selection_width: Cell::new(0.0), sender,
            active: Cell::new(true), applying: Cell::new(false), composing: Cell::new(false),
            native_action: Cell::new(false), touch: Cell::new(None), blank_press: OnceCell::new(),
        });
        let view: Retained<Self> = unsafe {
            msg_send![super(view), initWithFrame: CGRect::ZERO, textContainer: None::<&NSTextContainer>]
        };
        view.setOpaque(false);
        view.setBackgroundColor(Some(&UIColor::clearColor()));
        view.setTextColor(Some(&UIColor::clearColor()));
        view.setScrollEnabled(text.cursor.is_some());
        view.setDelaysContentTouches(false);
        view.setShowsVerticalScrollIndicator(false);
        view.setShowsHorizontalScrollIndicator(false);
        view.setContentInsetAdjustmentBehavior(UIScrollViewContentInsetAdjustmentBehavior::Never);
        view.setTextContainerInset(UIEdgeInsets {top: 0.0, left: 0.0, bottom: 0.0, right: 0.0});
        view.textContainer().setLineFragmentPadding(0.0);
        view.setSelectable(true);
        view.setEditable(text.cursor.is_some());
        unsafe {view.setDelegate(Some(ProtocolObject::from_ref(&*view)));}
        container.addSubview(&view);
        if text.cursor.is_some() {
            view.setAlwaysBounceVertical(true);
            // Fitting editors still need UIKit to recognize pans for the page.
            // The scroll delegate removes native overscroll instead of disabling recognition.
            view.setBounces(true);
            unsafe {view.panGestureRecognizer().addTarget_action(&view, objc2::sel!(editorPan:));}
            return view;
        }
        // UIKit's word-selection press replaces blank-paragraph selections.
        let press = unsafe {
            UILongPressGestureRecognizer::initWithTarget_action(
                UILongPressGestureRecognizer::alloc(mtm), Some(&*view), Some(objc2::sel!(blankLinePress:)),
            )
        };
        press.setCancelsTouchesInView(false);
        press.setDelegate(Some(ProtocolObject::from_ref(&*view)));
        if let Some(gestures) = view.gestureRecognizers() {
            for gesture in gestures {
                if gesture.downcast_ref::<UILongPressGestureRecognizer>().is_some() {
                    gesture.requireGestureRecognizerToFail(&press);
                }
            }
        }
        for interaction in view.interactions() {
            if let Ok(interaction) = interaction.downcast::<UITextInteraction>() {
                for gesture in interaction.gesturesForFailureRequirements() {
                    gesture.requireGestureRecognizerToFail(&press);
                }
            }
        }
        view.addGestureRecognizer(&press);
        view.ivars().blank_press.set(press).unwrap();
        view.allow_tap_delivery();
        view
    }

    fn allow_tap_delivery(&self) {
        if self.isEditable() {return;}
        // Native text still handles selection, but its tap recognizers must not
        // delay or cancel the touch-up that the app needs to complete a tap.
        // UIKit can install recognizers lazily when the text becomes active.
        let mut gestures: Vec<_> = self.gestureRecognizers().into_iter().flat_map(|items| items.into_iter()).collect();
        for interaction in self.interactions() {
            if let Ok(interaction) = interaction.downcast::<UITextInteraction>() {
                gestures.extend(interaction.gesturesForFailureRequirements());
            }
        }
        for gesture in gestures {
            if gesture.downcast_ref::<UITapGestureRecognizer>().is_some() {
                gesture.setCancelsTouchesInView(false);
            }
            gesture.setDelaysTouchesBegan(false);
            gesture.setDelaysTouchesEnded(false);
        }
    }

    fn synchronize(&self, text: &Text, fonts: &mut HashMap<usize, CFRetained<CGFont>>, revision: u64) {
        self.ivars().applying.set(true);
        if self.ivars().revision.get() > revision {
            if !self.isEditable() {self.setContentOffset(CGPoint::ZERO);}
            self.ivars().applying.set(false);
            return
        }
        // Editable mirrors still reconcile native edits that the app may have rejected.
        if text.cursor.is_none() && self.ivars().snapshot.borrow().as_ref().is_some_and(|previous| {
            previous == text && previous.focused == text.focused && previous.anchor == text.anchor
        }) {
            self.setContentOffset(CGPoint::ZERO);
            self.ivars().applying.set(false);
            return
        }
        let was_focused = self.ivars().snapshot.borrow().as_ref().is_some_and(|text| text.focused);
        let mut snapshot = text.clone();
        self.setEditable(text.cursor.is_some());
        if self.isScrollEnabled() != self.isEditable() {self.setScrollEnabled(self.isEditable());}
        self.textContainer().setMaximumNumberOfLines(text.max_lines.unwrap_or(0) as usize);
        {
            let value: String = text.spans.iter().map(|span| span.text.as_str()).collect();
            let current = self.text().to_string();
            let previous = self.ivars().snapshot.borrow();
            let selection_changed = previous.as_ref().is_none_or(|previous| {
                previous.cursor != text.cursor || previous.anchor != text.anchor
            });
            let attributes_changed = previous.as_ref().is_none_or(|previous| {
                previous.spans != text.spans || previous.align != text.align
            });
            let style_changed = previous.as_ref().is_none_or(|previous| {
                previous.align != text.align || previous.spans.len() != text.spans.len()
                    || previous.spans.iter().zip(&text.spans).any(|(old, new)| {
                        old.font != new.font || old.font_size != new.font_size
                            || old.line_height != new.line_height || old.kerning != new.kerning
                    })
            });
            if current != value || attributes_changed {
                let attributed = NSMutableAttributedString::initWithString(
                    NSMutableAttributedString::alloc(), &NSString::from_str(&value),
                );
                let mut start = 0;
                let mut first_font = None;
                let mut typing = None;
                for span in &text.spans {
                    let font = fonts.entry(span.font.file_hash()).or_insert_with(|| {
                        let data = CFData::from_bytes(span.font.bytes());
                        let provider = CGDataProvider::with_cf_data(Some(&data)).unwrap();
                        CGFont::with_data_provider(&provider).unwrap()
                    });
                    let font = unsafe {
                        CTFont::with_graphics_font(font, span.font_size as f64, std::ptr::null(), None)
                    };
                    // CTFont and UIFont are toll-free bridged; UIKit retains each assigned font.
                    let font = unsafe {CFRetained::as_ptr(&font).cast::<UIFont>().as_ref()};
                    let paragraph = NSMutableParagraphStyle::new();
                    paragraph.setAlignment(match text.align {
                        Align::Left => NSTextAlignment::Left,
                        Align::Center => NSTextAlignment::Center,
                        Align::Right => NSTextAlignment::Right,
                    });
                    paragraph.setLineBreakMode(NSLineBreakMode::ByWordWrapping);
                    let height = span.line_height.unwrap_or_else(|| {
                        span.font.horizontal_line_metrics(span.font_size).unwrap().new_line_size
                    });
                    paragraph.setMinimumLineHeight(height as f64);
                    paragraph.setMaximumLineHeight(height as f64);
                    let color = if text.cursor.is_some() {
                        UIColor::colorWithRed_green_blue_alpha(
                            span.color.0 as f64 / 255.0, span.color.1 as f64 / 255.0,
                            span.color.2 as f64 / 255.0, span.color.3 as f64 / 255.0,
                        )
                    } else {UIColor::clearColor()};
                    let kern = NSNumber::new_f32(span.kerning);
                    let range = NSRange::new(start, span.text.encode_utf16().count());
                    unsafe {
                        attributed.addAttribute_value_range(NSFontAttributeName, font, range);
                        attributed.addAttribute_value_range(
                            NSForegroundColorAttributeName, &color, range,
                        );
                        attributed.addAttribute_value_range(NSParagraphStyleAttributeName, &paragraph, range);
                        attributed.addAttribute_value_range(
                            NSKernAttributeName, &kern, range,
                        );
                        if typing.is_none() {
                            typing = Some(NSDictionary::<NSString, AnyObject>::from_slices(
                                &[NSFontAttributeName, NSForegroundColorAttributeName,
                                    NSParagraphStyleAttributeName, NSKernAttributeName],
                                &[font.as_ref(), color.as_ref(), paragraph.as_ref(), kern.as_ref()],
                            ));
                        }
                    }
                    if first_font.is_none() {first_font = Some(font.retain());}
                    start += range.length;
                }
                if current != value {
                    if self.markedTextRange().is_some() {self.unmarkText();}
                    self.setFont(first_font.as_deref());
                    self.setAttributedText(Some(&attributed));
                    if let Some(undo) = self.undoManager() {undo.removeAllActions();}
                } else if attributed.length() == 0 && style_changed {
                    self.setFont(first_font.as_deref());
                } else {
                    let native = self.textStorage();
                    for key in unsafe {[
                        NSFontAttributeName, NSForegroundColorAttributeName,
                        NSParagraphStyleAttributeName, NSKernAttributeName,
                    ]} {
                        let mut index = 0;
                        while index < attributed.length() {
                            let mut actual_range = NSRange::new(0, 0);
                            let mut desired_range = NSRange::new(0, 0);
                            let actual = unsafe {
                                native.attribute_atIndex_effectiveRange(key, index, &mut actual_range)
                            };
                            let desired = unsafe {
                                attributed.attribute_atIndex_effectiveRange(key, index, &mut desired_range)
                            }.unwrap();
                            let end = (actual_range.location + actual_range.length)
                                .min(desired_range.location + desired_range.length);
                            let equal = actual.is_some_and(|actual| unsafe {
                                msg_send![&*actual, isEqual: &*desired]
                            });
                            if !equal {
                                unsafe {
                                    native.addAttribute_value_range(
                                        key, &desired, NSRange::new(index, end - index),
                                    );
                                }
                            }
                            index = end;
                        }
                    }
                }
                if text.cursor.is_some() && self.markedTextRange().is_none() && let Some(typing) = typing {
                    unsafe {self.setTypingAttributes(&typing);}
                }
            }
            // UIKit owns the caret during a tap or selection gesture. An unchanged
            // app frame must not restore the cursor from before that gesture.
            if self.markedTextRange().is_none()
                && (current != value || selection_changed
                    || (text.focused && !was_focused && !self.isFirstResponder()))
                && let Some(cursor) = text.cursor
            {
                let anchor = TextView::utf16(&value, text.anchor.unwrap_or(cursor));
                let cursor = TextView::utf16(&value, cursor);
                let desired = NSRange::new(cursor.min(anchor), cursor.abs_diff(anchor));
                let selection = self.selection();
                if selection != desired {self.select(desired);}
            }
            if self.markedTextRange().is_some() && let Some(previous) = previous.as_ref() {
                snapshot.cursor = previous.cursor;
                snapshot.anchor = previous.anchor;
            }
        }
        if self.ivars().sequence.get() <= revision {
            if text.focused && !was_focused && !self.isFirstResponder()
                && !self.becomeFirstResponder() {snapshot.focused = false;}
            if !text.focused && was_focused && self.isEditable() && self.isFirstResponder()
                && !self.resignFirstResponder() {snapshot.focused = true;}
        } else {
            // A newer native interaction may belong to another field. Defer this
            // frame's focus request without forgetting it before the next frame.
            snapshot.focused = was_focused;
        }
        *self.ivars().snapshot.borrow_mut() = Some(snapshot);
        if !self.isEditable() {self.setContentOffset(CGPoint::ZERO);}
        self.ivars().applying.set(false);
    }

    fn detach(&self) {
        self.ivars().active.set(false);
        self.resignFirstResponder();
        unsafe {self.setDelegate(None);}
        if let Some(container) = self.superview() {container.removeFromSuperview();}
        self.removeFromSuperview();
    }

    fn ready(&self) -> bool {self.ivars().active.get() && !self.ivars().applying.get()}

    fn selection_handle(&self, point: CGPoint) -> bool {
        if !objc2::available!(ios = 17.0) {return false}
        self.interactions().iter().any(|interaction| {
            let Ok(interaction) = interaction.downcast::<UITextSelectionDisplayInteraction>() else {
                return false
            };
            let cursor = interaction.cursorView();
            interaction.isActivated() && (ContainerView::contains_handle(
                &cursor, self.convertPoint_toView(point, Some(&cursor)),
            ) || interaction.handleViews().iter().any(|handle| {
                ContainerView::contains_handle(&handle, self.convertPoint_toView(point, Some(&handle)))
            }))
        })
    }

    fn blank_line(&self, point: CGPoint) -> Option<NSRange> {
        let caret = self.closestPositionToPoint(point)?;
        let offset = self.offsetFromPosition_toPosition(&self.beginningOfDocument(), &caret) as usize;
        let text = self.text().to_string();
        let byte = Self::utf8(&text, offset);
        if text.as_bytes().get(byte) == Some(&b'\n')
            && (byte == 0 || text[..byte].ends_with('\n')) {
            Some(NSRange::new(offset, 1))
        } else if byte == text.len() && text.ends_with('\n') {
            Some(NSRange::new(offset - 1, 1))
        } else {None}
    }

    fn send_text(&self) {
        if !self.ready() || !self.isEditable() {return}
        let text = self.text().to_string();
        let selection = self.selection();
        let range = Self::utf8(&text, selection.location)
            ..Self::utf8(&text, selection.location + selection.length);
        let _ = self.ivars().sender.unbounded_send(Action::SetText {
            edit: SetText {id: self.ivars().id, text, range}, revision: self.next_revision(),
        });
    }

    fn send_selection(&self, focus: Option<bool>) {
        if !self.ready() || !self.isEditable()
            || (focus != Some(false) && !self.isFirstResponder()) {return}
        let text = self.text().to_string();
        let selection = self.selection();
        let range = Range {
            start: Self::utf8(&text, selection.location),
            end: Self::utf8(&text, selection.location + selection.length),
        };
        let _ = self.ivars().sender.unbounded_send(Action::Selection {
            id: self.ivars().id, text, range, revision: self.next_revision(), focus, layout: None,
        });
    }

    fn next_revision(&self) -> u64 {
        let revision = self.ivars().sequence.get() + 1;
        self.ivars().sequence.set(revision);
        self.ivars().revision.set(revision);
        revision
    }

    fn selection(&self) -> NSRange {
        let Some(range) = self.selectedTextRange() else {return NSRange::new(0, 0)};
        let beginning = self.beginningOfDocument();
        let start = self.offsetFromPosition_toPosition(&beginning, &range.start()) as usize;
        let end = self.offsetFromPosition_toPosition(&beginning, &range.end()) as usize;
        NSRange::new(start, end - start)
    }

    fn select(&self, range: NSRange) {
        let beginning = self.beginningOfDocument();
        let start = self.positionFromPosition_offset(&beginning, range.location as isize).unwrap();
        let end = self.positionFromPosition_offset(&start, range.length as isize).unwrap();
        let range = self.textRangeFromPosition_toPosition(&start, &end).unwrap();
        self.setSelectedTextRange(Some(&range));
    }

    fn send_key(&self, key: Key) {
        if !self.ready() {return}
        for state in [KeyboardState::Pressed, KeyboardState::Released] {
            let _ = self.ivars().sender.unbounded_send(Action::Keyboard(KeyboardEvent {
                key: key.clone(), state, modifiers: Modifiers::default(),
            }));
        }
    }

    fn position(&self, touches: &NSSet<UITouch>) -> Option<(f32, f32)> {
        let parent = self.superview()?.superview()?;
        let point = touches.anyObject()?.locationInView(Some(&parent));
        Some((point.x as f32, point.y as f32))
    }

    fn send_mouse(&self, position: (f32, f32), state: MouseState) {
        if !self.ready() {return}
        let _ = self.ivars().sender.unbounded_send(Action::mouse(MouseEvent {
            position: Some(position), state,
        }, true));
    }

    fn send_pan(&self, position: Option<(f32, f32)>, state: MouseState) {
        let _ = self.ivars().sender.unbounded_send(Action::Mouse {
            event: MouseEvent {position, state}, touch: Some(Instant::now()),
        });
    }

    fn utf8(text: &str, offset: usize) -> usize {
        let mut units = 0;
        for (index, character) in text.char_indices() {
            if units + character.len_utf16() > offset {return index}
            units += character.len_utf16();
        }
        text.len()
    }

    fn utf16(text: &str, offset: usize) -> usize {
        text.char_indices().take_while(|(index, _)| *index < offset)
            .map(|(_, character)| character.len_utf16()).sum()
    }
}

define_class!(
    #[unsafe(super(UIView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Cell<CGRect>]
    struct ContainerView;

    unsafe impl NSObjectProtocol for ContainerView {}

    impl ContainerView {
        #[unsafe(method_id(hitTest:withEvent:))]
        fn hit_test(&self, point: CGPoint, event: Option<&UIEvent>) -> Option<Retained<UIView>> {
            if self.isHidden() || !CGRectContainsPoint(self.bounds(), point) {None} else {
                self.subviews().firstObject().and_then(|view| {
                    let view = view.downcast::<TextView>().unwrap();
                    let local = self.convertPoint_toView(point, Some(&view));
                    if view.selection_handle(local) {
                        let view: &UIView = &view;
                        Some(view.retain())
                    } else if CGRectContainsPoint(self.ivars().get(), point) {
                        view.allow_tap_delivery();
                        view.hitTest_withEvent(local, event)
                    } else {None}
                })
            }
        }
    }
);

impl ContainerView {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let view = Self::alloc(mtm).set_ivars(Cell::new(CGRect::ZERO));
        unsafe {msg_send![super(view), init]}
    }

    fn contains_handle(view: &UIView, point: CGPoint) -> bool {
        if view.isHidden() || view.alpha() <= 0.01 {return false}
        CGRectContainsPoint(view.bounds(), point) || view.subviews().iter().any(|child| {
            Self::contains_handle(&child, view.convertPoint_toView(point, Some(&child)))
        })
    }
}
