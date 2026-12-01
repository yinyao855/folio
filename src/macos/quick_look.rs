//! The shared panel asks the front window's responder chain for its controller.
//! Each explorer retains its own responder because the panel's delegate and data source are unretained.
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::rc::Rc;

use block2::RcBlock;
use futures::channel::mpsc::UnboundedSender;
use gpui::{Bounds, Pixels, Task};
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, NSObjectProtocol};
use objc2::{
    define_class, extern_class, extern_protocol, msg_send, ClassType, DefinedClass, MainThreadOnly,
    Message,
};
use objc2_app_kit::{
    NSEvent, NSEventMask, NSEventType, NSPanel, NSResponder, NSScreen, NSView, NSWindow,
    NSWindowDelegate,
};
use objc2_foundation::{MainThreadMarker, NSObject, NSPoint, NSRect, NSSize, NSString, NSURL};

#[link(name = "QuickLookUI", kind = "framework")]
extern "C" {}

#[link(name = "System")]
extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
}

// Quick Look can pump AppKit events. Leave the GPUI callback (and its AppCell
// borrow) before entering any panel method that can load or dismiss a preview.
fn on_next_main_turn<F: FnOnce() + 'static>(_: MainThreadMarker, work: F) {
    extern "C" fn run<F: FnOnce()>(context: *mut c_void) {
        // GCD invokes this once, on the same main thread that boxed the closure.
        let work = unsafe { Box::from_raw(context.cast::<F>()) };
        work();
    }
    unsafe {
        dispatch_async_f(
            &raw const _dispatch_main_q,
            Box::into_raw(Box::new(work)).cast(),
            run::<F>,
        );
    }
}

// The panel is shared by every window. A new show or close supersedes any
// queued work for the previous presentation, even if the panel is still hidden.
thread_local! {
    static PRESENTATION: Cell<u64> = const { Cell::new(0) };
}

#[derive(Clone, Copy)]
pub(crate) struct Presentation(u64);

impl Presentation {
    pub(crate) fn current() -> Self {
        Self(PRESENTATION.get())
    }

    pub(crate) fn next() -> Self {
        PRESENTATION.set(PRESENTATION.get().wrapping_add(1));
        Self::current()
    }

    pub(crate) fn is_current(self) -> bool {
        self.0 == PRESENTATION.get()
    }
}

extern_class!(
    #[unsafe(super(NSPanel, NSWindow, NSResponder, NSObject))]
    struct QLPreviewPanel;
);
extern_protocol!(
    unsafe trait QLPreviewPanelDataSource {}
);
extern_protocol!(
    unsafe trait QLPreviewPanelDelegate: NSWindowDelegate {}
);

pub(crate) fn arrow_delta(key: u16) -> Option<(i32, i32)> {
    match key {
        123 => Some((-1, 0)),
        124 => Some((1, 0)),
        125 => Some((0, 1)),
        126 => Some((0, -1)),
        _ => None,
    }
}

pub(crate) fn arrow_index((dx, dy): (i32, i32), current: isize, count: usize) -> isize {
    current.saturating_add((dx + dy) as isize).clamp(0, count.saturating_sub(1) as isize)
}

// Shared with prepaint so scrolling or resizing updates the animation origin
// even when the preview item hasn't changed and no reload is needed.
pub(crate) type SourceFrame = Rc<RefCell<Option<(PathBuf, Bounds<Pixels>)>>>;

pub(crate) fn source_rect(
    bounds: Bounds<Pixels>,
    view: NSRect,
    flipped: bool,
    to_screen: impl FnOnce(NSRect) -> NSRect,
) -> NSRect {
    if bounds.is_empty() {
        return NSRect::ZERO;
    }
    let size = NSSize::new(bounds.size.width.into(), bounds.size.height.into());
    let top = f64::from(bounds.origin.y);
    let y = if flipped { top } else { view.size.height - top - size.height };
    let origin = NSPoint::new(view.origin.x + f64::from(bounds.origin.x), view.origin.y + y);
    to_screen(NSRect::new(origin, size))
}

struct PreviewState {
    view: Weak<NSView>,
    source: SourceFrame,
    arrows: UnboundedSender<(i32, i32)>,
    detached: Cell<bool>,
    sync_revision: Cell<u64>,
    items: RefCell<Vec<PathBuf>>,
    index: Cell<isize>,
    monitor: RefCell<Option<Retained<AnyObject>>>,
}

define_class!(
    #[unsafe(super(NSResponder))]
    #[name = "FolioQuickLookController"]
    #[ivars = PreviewState]
    struct Controller;

    unsafe impl NSObjectProtocol for Controller {}
    unsafe impl NSWindowDelegate for Controller {}
    unsafe impl QLPreviewPanelDataSource for Controller {
        #[unsafe(method(numberOfPreviewItemsInPreviewPanel:))]
        fn count(&self, _panel: &QLPreviewPanel) -> isize {
            self.ivars().items.borrow().len() as isize
        }

        #[unsafe(method_id(previewPanel:previewItemAtIndex:))]
        fn item(&self, _panel: &QLPreviewPanel, index: isize) -> Option<Retained<NSURL>> {
            let items = self.ivars().items.borrow();
            items.get(index as usize).and_then(|path| match path.to_str() {
                Some(s) => Some(NSURL::fileURLWithPath(&NSString::from_str(s))),
                None => NSURL::from_path(path, path.is_dir(), None),
            })
        }
    }

    unsafe impl QLPreviewPanelDelegate for Controller {
        #[unsafe(method(previewPanel:sourceFrameOnScreenForPreviewItem:))]
        fn source_frame(&self, _panel: &QLPreviewPanel, item: &AnyObject) -> NSRect {
            let state = self.ivars();
            let Some(path) = item.downcast_ref::<NSURL>().and_then(NSURL::to_file_path) else {
                return NSRect::ZERO;
            };
            let Some(bounds) = state.source.borrow().as_ref()
                .filter(|(anchor, _)| *anchor == path).map(|(_, bounds)| *bounds)
            else { return NSRect::ZERO };
            let Some(view) = state.view.load() else { return NSRect::ZERO };
            let Some(window) = view.window() else { return NSRect::ZERO };
            source_rect(bounds, view.bounds(), view.isFlipped(), |local| {
                window.convertRectToScreen(view.convertRect_toView(local, None))
            })
        }

        #[unsafe(method(previewPanel:handleEvent:))]
        fn handle_event(&self, _panel: &QLPreviewPanel, event: &NSEvent) -> bool {
            self.handle_key(event)
        }
    }

    impl Controller {
        #[unsafe(method(acceptsPreviewPanelControl:))]
        fn accepts(&self, _panel: &QLPreviewPanel) -> bool {
            !self.ivars().detached.get() && !self.ivars().items.borrow().is_empty()
        }

        #[unsafe(method(beginPreviewPanelControl:))]
        fn begin(&self, panel: &QLPreviewPanel) {
            unsafe {
                let _: () = msg_send![panel, setDataSource: self];
                let _: () = msg_send![panel, setDelegate: self];
            }
            self.defer_for_panel(Controller::reload);
            // The delegate only receives events the displayed preview didn't consume.
            // Catch panel key-downs before a PDF or movie uses its arrows for scrolling/seeking.
            let controller = Weak::new(self);
            let panel = Weak::new(panel);
            let handler = RcBlock::new(move |event: NonNull<NSEvent>| {
                let e = unsafe { event.as_ref() };
                if let (Some(controller), Some(panel)) = (controller.load(), panel.load()) {
                    if e.window(controller.mtm()).as_deref() == Some(panel.as_ref())
                        && controller.handle_key(e)
                    {
                        return std::ptr::null_mut();
                    }
                }
                event.as_ptr()
            });
            self.ivars().monitor.replace(unsafe {
                NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &handler)
            });
        }

        #[unsafe(method(endPreviewPanelControl:))]
        fn end(&self, panel: &QLPreviewPanel) {
            if let Some(monitor) = self.ivars().monitor.take() {
                unsafe { NSEvent::removeMonitor(&monitor) };
            }
            unsafe {
                let _: () = msg_send![panel, setDelegate: None::<&AnyObject>];
                let _: () = msg_send![panel, setDataSource: None::<&AnyObject>];
            }
        }
    }
);

impl Controller {
    fn defer_for_panel(&self, work: impl FnOnce(&Self, &QLPreviewPanel) + 'static) {
        let request = Presentation::current();
        let controller = self.retain();
        on_next_main_turn(self.mtm(), move || {
            if !controller.is_current(request) {
                return;
            }
            if let Some(panel) = existing_panel().filter(|p| controller.controls(p)) {
                work(&controller, &panel);
            }
        });
    }

    fn is_current(&self, request: Presentation) -> bool {
        request.is_current() && !self.ivars().detached.get()
    }

    fn controls(&self, panel: &QLPreviewPanel) -> bool {
        let current: *const AnyObject = unsafe { msg_send![panel, currentController] };
        std::ptr::eq(current, self as *const Controller as *const AnyObject)
    }

    fn reload(&self, panel: &QLPreviewPanel) {
        let request = Presentation::current();
        unsafe {
            let _: () = msg_send![panel, reloadData];
            if self.is_current(request) && self.controls(panel) {
                let _: () = msg_send![panel, setCurrentPreviewItemIndex: self.ivars().index.get()];
            }
        }
    }

    fn handle_key(&self, event: &NSEvent) -> bool {
        if event.r#type() != NSEventType::KeyDown {
            return false;
        }
        let key = event.keyCode();
        if key == 49 {
            return close_if_visible();
        }
        let Some(delta) = arrow_delta(key) else { return false };
        match self.ivars().items.borrow().len() {
            0 => return false,
            1 => { let _ = self.ivars().arrows.unbounded_send(delta); }
            _ => self.defer_for_panel(move |controller, panel| {
                let current: isize = unsafe { msg_send![panel, currentPreviewItemIndex] };
                let count = controller.ivars().items.borrow().len();
                if count > 1 {
                    let index = arrow_index(delta, current, count);
                    controller.ivars().index.set(index);
                    unsafe {
                        let _: () = msg_send![panel, setCurrentPreviewItemIndex: index];
                    }
                }
            }),
        }
        true
    }
}

fn shared_panel() -> Retained<QLPreviewPanel> {
    unsafe { msg_send![QLPreviewPanel::class(), sharedPreviewPanel] }
}

fn existing_panel() -> Option<Retained<QLPreviewPanel>> {
    let exists: bool = unsafe { msg_send![QLPreviewPanel::class(), sharedPreviewPanelExists] };
    exists.then(shared_panel)
}

pub(crate) fn close_if_visible() -> bool {
    let request = Presentation::next();
    if let Some(panel) = existing_panel() {
        let visible = panel.isVisible();
        on_next_main_turn(panel.mtm(), move || {
            if request.is_current() && panel.isVisible() {
                panel.orderOut(None);
            }
        });
        visible
    } else {
        false
    }
}

pub(crate) struct QuickLook {
    controller: Retained<Controller>,
    _arrow_task: Task<()>,
}

impl QuickLook {
    pub(crate) fn attach(
        window: &gpui::Window, source: SourceFrame, arrows: UnboundedSender<(i32, i32)>,
        arrow_task: Task<()>,
    ) -> Option<Self> {
        let view = unsafe { &*super::ns_view_ptr(window)?.cast::<NSView>() };
        let this = Controller::alloc(view.mtm()).set_ivars(PreviewState {
            view: Weak::new(view),
            source,
            arrows,
            detached: Cell::new(false),
            sync_revision: Cell::new(0),
            items: RefCell::default(),
            index: Cell::new(0),
            monitor: RefCell::default(),
        });
        let controller: Retained<Controller> = unsafe { msg_send![super(this), init] };
        unsafe {
            controller.setNextResponder(view.nextResponder().as_deref());
            view.setNextResponder(Some(&controller));
        }
        Some(Self {
            controller,
            _arrow_task: arrow_task,
        })
    }

    pub(crate) fn show(&self, paths: Vec<PathBuf>, index: usize) {
        let controller = self.controller.clone();
        let request = Presentation::next();
        on_next_main_turn(controller.mtm(), move || {
            if controller.is_current(request) {
                controller.show(paths, index, request);
            }
        });
    }

    pub(crate) fn is_visible(&self) -> bool {
        existing_panel().is_some_and(|panel| panel.isVisible() && self.controller.controls(&panel))
    }

    pub(crate) fn sync(&self, paths: Vec<PathBuf>, index: usize) {
        let state = self.controller.ivars();
        let revision = state.sync_revision.get().wrapping_add(1);
        state.sync_revision.set(revision);
        self.controller.defer_for_panel(move |controller, panel| {
            if controller.ivars().sync_revision.get() == revision && panel.isVisible() {
                controller.sync(panel, paths, index);
            }
        });
    }
}

impl Controller {
    fn show(&self, paths: Vec<PathBuf>, index: usize, request: Presentation) {
        // Quick Look creates its preview view using the first screen's scale.
        if paths.is_empty() || NSScreen::screens(self.mtm()).is_empty() {
            return;
        }
        self.ivars().items.replace(paths);
        self.ivars().index.set(index as isize);
        let panel = shared_panel();
        // A hidden panel can already be controlled by this window. Otherwise
        // Quick Look will load the items through beginPreviewPanelControl:.
        if self.controls(&panel) {
            self.reload(&panel);
        } else {
            unsafe {
                let _: () = msg_send![&*panel, updateController];
            }
        }
        if self.is_current(request) {
            panel.makeKeyAndOrderFront(None);
        }
    }

    fn sync(&self, panel: &QLPreviewPanel, paths: Vec<PathBuf>, index: usize) {
        if paths.is_empty() {
            panel.orderOut(None);
            return;
        }
        let state = self.ivars();
        state.index.set(index as isize);
        if *state.items.borrow() != paths {
            state.items.replace(paths);
            self.reload(panel);
        } else {
            unsafe {
                let _: () = msg_send![panel, setCurrentPreviewItemIndex: index as isize];
            }
        }
    }
}

impl Drop for QuickLook {
    fn drop(&mut self) {
        self.controller.ivars().detached.set(true);
        if let Some(view) = self.controller.ivars().view.load() {
            unsafe {
                if view.nextResponder().as_deref() == Some(&self.controller) {
                    view.setNextResponder(self.controller.nextResponder().as_deref());
                }
            }
        }
        // The panel's delegate/data source are unretained. Keep its responder
        // alive through cleanup and only dismiss a panel it still controls.
        let controller = self.controller.clone();
        on_next_main_turn(controller.mtm(), move || {
            if let Some(panel) = existing_panel().filter(|p| controller.controls(p)) {
                panel.orderOut(None);
                if controller.controls(&panel) {
                    unsafe {
                        let _: () = msg_send![&*panel, updateController];
                    }
                }
            }
        });
    }
}

#[test]
fn source_frame_delegate_matches_quick_look_runtime_encoding() {
    use objc2::{ffi, runtime::{AnyProtocol, Bool}, sel};
    use objc2_foundation::NSMethodSignature;
    use std::ffi::CStr;

    let selector = sel!(previewPanel:sourceFrameOnScreenForPreviewItem:);
    let protocol = AnyProtocol::get(c"QLPreviewPanelDelegate").unwrap();
    let class = Controller::class();
    assert!(class.conforms_to(protocol));
    class.verify_sel::<(&QLPreviewPanel, &AnyObject), NSRect>(selector).unwrap();
    let method = class.instance_method(selector).unwrap();
    let description = unsafe {
        ffi::protocol_getMethodDescription(protocol, selector, Bool::NO, Bool::YES)
    };
    let types = NonNull::new(description.types.cast_mut()).unwrap();
    let signature = unsafe { NSMethodSignature::signatureWithObjCTypes(types) }.unwrap();
    let expected = unsafe { CStr::from_ptr(signature.methodReturnType().as_ptr()) };
    assert_eq!(method.return_type().to_bytes(), expected.to_bytes());
    assert_eq!(signature.methodReturnLength(), std::mem::size_of::<NSRect>());
}
