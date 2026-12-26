//! Follows fingers that scroll on a precision touchpad, with Direct Manipulation. Without it,
//! Windows turns them into messages of a mouse wheel, which don't tell when they start and end.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ops::Deref;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use tracing::warn;
use windows_sys::core::{IUnknown, GUID, HRESULT};
use windows_sys::Win32::Foundation::{E_NOINTERFACE, FALSE, HWND, RECT, S_OK};
use windows_sys::Win32::Graphics::Dwm::DwmFlush;
use windows_sys::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::dpi::PhysicalPosition;
use crate::event::{Event, MouseScrollDelta, TouchPhase, WindowEvent};
use crate::platform_impl::platform::definitions::*;
use crate::platform_impl::platform::event_loop::UPDATE_TOUCHPAD_MSG_ID;
use crate::platform_impl::platform::{WindowId, DEVICE_ID};
use crate::window::WindowId as RootWindowId;

/// The size of the area that Direct Manipulation believes to move. Nothing is drawn there, only
/// how far it moved matters.
const VIEWPORT_SIZE: i32 = 1000;

pub struct Touchpad {
    window: HWND,
    manager: ComPtr<IDirectManipulationManager>,
    update_manager: ComPtr<IDirectManipulationUpdateManager>,
    viewport: ComPtr<IDirectManipulationViewport>,
    handler: ComPtr<Handler>,
    handler_cookie: u32,
}

impl Touchpad {
    /// COM has to be initialized. Returns `None` if Direct Manipulation isn't available.
    pub fn new(window: HWND, send_event: Box<dyn Fn(Event<()>)>) -> Option<Self> {
        match unsafe { Self::create(window, send_event) } {
            Ok(touchpad) => Some(touchpad),
            Err(error) => {
                warn!("Direct Manipulation isn't available: {error:#x}");
                None
            },
        }
    }

    unsafe fn create(window: HWND, send_event: Box<dyn Fn(Event<()>)>) -> Result<Self, HRESULT> {
        unsafe {
            let manager = ComPtr::<IDirectManipulationManager>::create(|object| {
                CoCreateInstance(
                    &CLSID_DirectManipulationManager,
                    ptr::null_mut(),
                    CLSCTX_INPROC_SERVER,
                    &IID_IDirectManipulationManager,
                    object,
                )
            })?;
            let update_manager = ComPtr::create(|object| {
                ((*manager.lpVtbl).GetUpdateManager)(
                    manager.0,
                    &IID_IDirectManipulationUpdateManager,
                    object,
                )
            })?;
            let viewport = ComPtr::<IDirectManipulationViewport>::create(|object| {
                ((*manager.lpVtbl).CreateViewport)(
                    manager.0,
                    ptr::null_mut(),
                    window,
                    &IID_IDirectManipulationViewport,
                    object,
                )
            })?;

            let viewport_vtbl = &*viewport.lpVtbl;
            // It doesn't go on by itself after the fingers are lifted: that's up to the app, like
            // on Wayland.
            check((viewport_vtbl.ActivateConfiguration)(
                viewport.0,
                DIRECTMANIPULATION_CONFIGURATION_INTERACTION
                    | DIRECTMANIPULATION_CONFIGURATION_TRANSLATION_X
                    | DIRECTMANIPULATION_CONFIGURATION_TRANSLATION_Y
                    | DIRECTMANIPULATION_CONFIGURATION_RAILS_X
                    | DIRECTMANIPULATION_CONFIGURATION_RAILS_Y,
            ))?;
            check((viewport_vtbl.SetViewportOptions)(
                viewport.0,
                DIRECTMANIPULATION_VIEWPORT_OPTIONS_MANUALUPDATE,
            ))?;
            let rect = RECT { left: 0, top: 0, right: VIEWPORT_SIZE, bottom: VIEWPORT_SIZE };
            check((viewport_vtbl.SetViewportRect)(viewport.0, &rect))?;

            let handler = Handler::new(window, send_event);
            let mut handler_cookie = 0;
            check((viewport_vtbl.AddEventHandler)(
                viewport.0,
                window,
                &mut (*handler.0).viewport_events,
                &mut handler_cookie,
            ))?;

            // From here on, dropping it undoes everything.
            let touchpad =
                Self { window, manager, update_manager, viewport, handler, handler_cookie };
            check(((*touchpad.manager.lpVtbl).Activate)(touchpad.manager.0, window))?;
            check((viewport_vtbl.Enable)(touchpad.viewport.0))?;
            touchpad.update();
            Ok(touchpad)
        }
    }

    /// Follows the fingers behind a pointer, which just started to move. Returns whether that
    /// worked.
    pub fn follow(&self, pointer_id: u32) -> bool {
        if unsafe { ((*self.viewport.lpVtbl).SetContact)(self.viewport.0, pointer_id) } < 0 {
            return false;
        }
        self.handler.start();
        // That took some frames. Fingers that are lifted before the next update don't move
        // anything, so it can't wait.
        self.update();
        true
    }

    /// Sends what the fingers did since the last time.
    pub fn update(&self) {
        self.handler.is_update_posted.store(false, Ordering::Relaxed);
        unsafe { ((*self.update_manager.lpVtbl).Update)(self.update_manager.0, ptr::null_mut()) };
    }
}

impl Drop for Touchpad {
    fn drop(&mut self) {
        self.handler.stop_updates();
        unsafe {
            let viewport_vtbl = &*self.viewport.lpVtbl;
            (viewport_vtbl.Stop)(self.viewport.0);
            (viewport_vtbl.RemoveEventHandler)(self.viewport.0, self.handler_cookie);
            (viewport_vtbl.Abandon)(self.viewport.0);
            ((*self.manager.lpVtbl).Deactivate)(self.manager.0, self.window);
        }
    }
}

/// Gets told what the fingers do.
#[repr(C)]
struct Handler {
    // It has to come first, as this is also what `IUnknown` is.
    viewport_events: IDirectManipulationViewportEventHandler,
    interaction_events: IDirectManipulationInteractionEventHandler,
    refcount: AtomicUsize,
    window: HWND,
    send_event: Box<dyn Fn(Event<()>)>,
    /// How far the fingers moved until now.
    offset: Cell<(f32, f32)>,
    is_scrolling: Cell<bool>,
    /// While there's something to update, what stops doing it.
    are_updates_needed: RefCell<Option<Arc<AtomicBool>>>,
    /// Whether an update still waits in the message queue.
    is_update_posted: Arc<AtomicBool>,
}

impl Handler {
    fn new(window: HWND, send_event: Box<dyn Fn(Event<()>)>) -> ComPtr<Self> {
        ComPtr(Box::into_raw(Box::new(Self {
            viewport_events: IDirectManipulationViewportEventHandler {
                lpVtbl: &VIEWPORT_EVENT_HANDLER_VTBL,
            },
            interaction_events: IDirectManipulationInteractionEventHandler {
                lpVtbl: &INTERACTION_EVENT_HANDLER_VTBL,
            },
            refcount: AtomicUsize::new(1),
            window,
            send_event,
            offset: Cell::new((0., 0.)),
            is_scrolling: Cell::new(false),
            are_updates_needed: RefCell::new(None),
            is_update_posted: Arc::new(AtomicBool::new(false)),
        })))
    }

    fn move_to(&self, offset: (f32, f32)) {
        let last = self.offset.replace(offset);
        if offset != last {
            self.start();
            self.scroll(
                PhysicalPosition::new((offset.0 - last.0).into(), (offset.1 - last.1).into()),
                TouchPhase::Moved,
            );
        }
    }

    /// How far they moved gets known some frames later, so this comes on its own.
    fn start(&self) {
        if !self.is_scrolling.replace(true) {
            self.scroll(PhysicalPosition::new(0., 0.), TouchPhase::Started);
        }
    }

    fn end(&self) {
        if self.is_scrolling.replace(false) {
            self.scroll(PhysicalPosition::new(0., 0.), TouchPhase::Ended);
        }
    }

    fn scroll(&self, delta: PhysicalPosition<f64>, phase: TouchPhase) {
        (self.send_event)(Event::WindowEvent {
            window_id: RootWindowId(WindowId(self.window)),
            event: WindowEvent::MouseWheel {
                device_id: DEVICE_ID,
                delta: MouseScrollDelta::PixelDelta(delta),
                phase,
            },
        });
    }

    /// Updates with every frame of the screen.
    fn start_updates(&self) {
        self.stop_updates();
        let are_needed = Arc::new(AtomicBool::new(true));
        *self.are_updates_needed.borrow_mut() = Some(are_needed.clone());
        let is_posted = self.is_update_posted.clone();
        let window = self.window;
        thread::spawn(move || {
            while are_needed.load(Ordering::Relaxed) {
                // They don't pile up if the app is slower than the screen.
                if !is_posted.swap(true, Ordering::Relaxed)
                    && unsafe { PostMessageW(window, UPDATE_TOUCHPAD_MSG_ID.get(), 0, 0) } == FALSE
                {
                    is_posted.store(false, Ordering::Relaxed);
                }
                if unsafe { DwmFlush() } < 0 {
                    thread::sleep(Duration::from_millis(16));
                }
            }
        });
    }

    fn stop_updates(&self) {
        if let Some(are_needed) = self.are_updates_needed.borrow_mut().take() {
            are_needed.store(false, Ordering::Relaxed);
        }
    }

    unsafe fn query_interface(&self, riid: *const GUID, object: *mut *mut c_void) -> HRESULT {
        let is = |id: GUID| {
            let riid = unsafe { &*riid };
            (riid.data1, riid.data2, riid.data3, riid.data4)
                == (id.data1, id.data2, id.data3, id.data4)
        };
        let (interface, result) =
            if is(IID_IUnknown) || is(IID_IDirectManipulationViewportEventHandler) {
                (&self.viewport_events as *const _ as *mut c_void, S_OK)
            } else if is(IID_IDirectManipulationInteractionEventHandler) {
                (&self.interaction_events as *const _ as *mut c_void, S_OK)
            } else {
                (ptr::null_mut(), E_NOINTERFACE)
            };
        if result == S_OK {
            self.add_ref();
        }
        unsafe { *object = interface };
        result
    }

    fn add_ref(&self) -> u32 {
        self.refcount.fetch_add(1, Ordering::Relaxed) as u32 + 1
    }

    unsafe fn release(this: *const Self) -> u32 {
        let count = unsafe { (*this).refcount.fetch_sub(1, Ordering::AcqRel) } - 1;
        if count == 0 {
            drop(unsafe { Box::from_raw(this as *mut Self) });
        }
        count as u32
    }

    unsafe fn from_viewport_events<T>(this: *mut T) -> *const Self {
        this as *const Self
    }

    unsafe fn from_interaction_events<T>(this: *mut T) -> *const Self {
        // It comes right after the other interface, which is a pointer.
        unsafe { (this as *const IDirectManipulationViewportEventHandler).sub(1) as *const Self }
    }
}

unsafe extern "system" fn viewport_query_interface(
    this: *mut IUnknown,
    riid: *const GUID,
    object: *mut *mut c_void,
) -> HRESULT {
    unsafe { (*Handler::from_viewport_events(this)).query_interface(riid, object) }
}

unsafe extern "system" fn viewport_add_ref(this: *mut IUnknown) -> u32 {
    unsafe { (*Handler::from_viewport_events(this)).add_ref() }
}

unsafe extern "system" fn viewport_release(this: *mut IUnknown) -> u32 {
    unsafe { Handler::release(Handler::from_viewport_events(this)) }
}

unsafe extern "system" fn on_viewport_status_changed(
    this: *mut IDirectManipulationViewportEventHandler,
    viewport: *mut IDirectManipulationViewport,
    current: DIRECTMANIPULATION_STATUS,
    _previous: DIRECTMANIPULATION_STATUS,
) -> HRESULT {
    let handler = unsafe { &*Handler::from_viewport_events(this) };
    if current != DIRECTMANIPULATION_READY {
        return S_OK;
    }
    // The next time starts from the same place again. That also ends with being ready, but then
    // there's nothing to do.
    let result = if handler.offset.take() == (0., 0.) {
        S_OK
    } else {
        let size = VIEWPORT_SIZE as f32;
        unsafe { ((*(*viewport).lpVtbl).ZoomToRect)(viewport, 0., 0., size, size, FALSE) }
    };
    handler.end();
    result
}

unsafe extern "system" fn on_viewport_updated(
    _this: *mut IDirectManipulationViewportEventHandler,
    _viewport: *mut IDirectManipulationViewport,
) -> HRESULT {
    S_OK
}

unsafe extern "system" fn on_content_updated(
    this: *mut IDirectManipulationViewportEventHandler,
    _viewport: *mut IDirectManipulationViewport,
    content: *mut IDirectManipulationContent,
) -> HRESULT {
    let handler = unsafe { &*Handler::from_viewport_events(this) };
    let mut transform = [0.; 6];
    let result = unsafe {
        ((*(*content).lpVtbl).GetContentTransform)(
            content,
            transform.as_mut_ptr(),
            transform.len() as u32,
        )
    };
    if result >= 0 {
        handler.move_to((transform[4], transform[5]));
    }
    result
}

static VIEWPORT_EVENT_HANDLER_VTBL: IDirectManipulationViewportEventHandlerVtbl =
    IDirectManipulationViewportEventHandlerVtbl {
        parent: IUnknownVtbl {
            QueryInterface: viewport_query_interface,
            AddRef: viewport_add_ref,
            Release: viewport_release,
        },
        OnViewportStatusChanged: on_viewport_status_changed,
        OnViewportUpdated: on_viewport_updated,
        OnContentUpdated: on_content_updated,
    };

unsafe extern "system" fn interaction_query_interface(
    this: *mut IUnknown,
    riid: *const GUID,
    object: *mut *mut c_void,
) -> HRESULT {
    unsafe { (*Handler::from_interaction_events(this)).query_interface(riid, object) }
}

unsafe extern "system" fn interaction_add_ref(this: *mut IUnknown) -> u32 {
    unsafe { (*Handler::from_interaction_events(this)).add_ref() }
}

unsafe extern "system" fn interaction_release(this: *mut IUnknown) -> u32 {
    unsafe { Handler::release(Handler::from_interaction_events(this)) }
}

unsafe extern "system" fn on_interaction(
    this: *mut IDirectManipulationInteractionEventHandler,
    _viewport: *mut IDirectManipulationViewport,
    interaction: DIRECTMANIPULATION_INTERACTION_TYPE,
) -> HRESULT {
    let handler = unsafe { &*Handler::from_interaction_events(this) };
    match interaction {
        DIRECTMANIPULATION_INTERACTION_BEGIN => handler.start_updates(),
        DIRECTMANIPULATION_INTERACTION_END => {
            handler.stop_updates();
            // It doesn't get ready again if the fingers hardly moved.
            handler.end();
        },
        _ => {},
    }
    S_OK
}

static INTERACTION_EVENT_HANDLER_VTBL: IDirectManipulationInteractionEventHandlerVtbl =
    IDirectManipulationInteractionEventHandlerVtbl {
        parent: IUnknownVtbl {
            QueryInterface: interaction_query_interface,
            AddRef: interaction_add_ref,
            Release: interaction_release,
        },
        OnInteraction: on_interaction,
    };

/// Owns a reference to a COM object.
struct ComPtr<T>(*mut T);

impl<T> ComPtr<T> {
    unsafe fn create(create: impl FnOnce(*mut *mut c_void) -> HRESULT) -> Result<Self, HRESULT> {
        let mut object = ptr::null_mut();
        check(create(&mut object))?;
        Ok(Self(object as *mut T))
    }
}

impl<T> Deref for ComPtr<T> {
    type Target = T;

    fn deref(&self) -> &T {
        unsafe { &*self.0 }
    }
}

impl<T> Drop for ComPtr<T> {
    fn drop(&mut self) {
        // Every COM object starts with the methods of `IUnknown`.
        unsafe { ((**(self.0 as *mut *const IUnknownVtbl)).Release)(self.0 as *mut IUnknown) };
    }
}

fn check(result: HRESULT) -> Result<(), HRESULT> {
    if result < 0 {
        Err(result)
    } else {
        Ok(())
    }
}
