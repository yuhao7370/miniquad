//! MacOs implementation is basically a mix between
//! sokol_app's objective C code and Makepad's (<https://github.com/makepad/makepad/blob/live/platform/src/platform/apple>)
//! platform implementation
//!
use objc::runtime::Protocol;
use {
    crate::{
        conf::{self, AppleGfxApi, Conf},
        event::{EventHandler, KeyCode, KeyMods, TouchPhase},
        fs,
        native::{
            apple::{
                apple_util::{self, *},
                frameworks::{self, *},
            },
            NativeDisplayData,
        },
        native_display,
        window::{self, ImeEvent},
    },
    std::{
        cell::{Cell, RefCell},
        collections::VecDeque,
        os::raw::c_void,
        sync::{
            atomic::{AtomicU32, AtomicU64, Ordering},
            mpsc, Arc, Mutex,
        },
        thread::{self},
    },
};

#[cfg(ios_metal_presenter)]
extern "C" {
    fn mq_supports_presenter(window: ObjcId) -> i32;
    fn mq_begin_frame(
        view: &Object,
        scale: f32,
        fb: *mut u32,
        width: *mut i32,
        height: *mut i32,
    ) -> i32;
    fn mq_present_frame(view: &Object);
    fn mq_current_gl_framebuffer() -> u32;
}

extern "C" {
    static UIApplicationLaunchOptionsURLKey: ObjcId;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFBooleanTrue: ObjcId;
}

static OPENED_URLS: Mutex<VecDeque<(usize, bool)>> = Mutex::new(VecDeque::new());
static IOS_DIAGNOSTIC_SEQUENCE: AtomicU64 = AtomicU64::new(1);
static IOS_DIAGNOSTICS: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

static REQUESTED_DRAWABLE_SCALE: AtomicU32 = AtomicU32::new(0x3f80_0000); // 1.0f32
thread_local! {
    static DRAWABLE_FRAMEBUFFER: Cell<Option<u32>> = const { Cell::new(None) };
}

pub(crate) fn set_render_scale(scale: f32) -> bool {
    if window::apple_gfx_api() != AppleGfxApi::OpenGl {
        return false;
    }
    REQUESTED_DRAWABLE_SCALE.store(scale.to_bits(), Ordering::Relaxed);
    true
}

pub(crate) fn drawable_framebuffer() -> Option<u32> {
    DRAWABLE_FRAMEBUFFER.with(Cell::get)
}

const MAX_IOS_DIAGNOSTICS: usize = 12;

pub type OpenedUrlHandler = unsafe fn(*mut c_void);

static OPENED_URL_HANDLER: Mutex<Option<OpenedUrlHandler>> = Mutex::new(None);

pub fn set_opened_url_handler(handler: OpenedUrlHandler) {
    *OPENED_URL_HANDLER.lock().unwrap() = Some(handler);
    push_ios_diagnostic("handler.registered".to_owned());
}

pub fn push_ios_diagnostic(message: String) {
    let sequence = IOS_DIAGNOSTIC_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let message = format!("{sequence}: {message}");
    eprintln!("[miniquad] {message}");

    let mut diagnostics = IOS_DIAGNOSTICS.lock().unwrap();
    if diagnostics.len() >= MAX_IOS_DIAGNOSTICS {
        diagnostics.pop_front();
    }
    diagnostics.push_back(message);
}

pub fn take_ios_diagnostics() -> Vec<String> {
    IOS_DIAGNOSTICS.lock().unwrap().drain(..).collect()
}

pub struct OpenedUrl {
    url: *mut c_void,
    access_started: bool,
}

impl OpenedUrl {
    pub fn as_ptr(&self) -> *mut c_void {
        self.url
    }
}

impl Drop for OpenedUrl {
    fn drop(&mut self) {
        unsafe {
            if self.access_started {
                msg_send_![self.url as ObjcId, stopAccessingSecurityScopedResource];
            }
            msg_send_![self.url as ObjcId, release];
        }
    }
}

fn enqueue_opened_url(url: ObjcId) {
    if url.is_null() {
        return;
    }

    let mut opened_urls = OPENED_URLS.lock().unwrap();
    unsafe {
        msg_send_![url, retain];
        let access_started: BOOL = msg_send![url, startAccessingSecurityScopedResource];
        opened_urls.push_back((url as usize, access_started != NO));
    }
}

fn dispatch_opened_url(url: ObjcId) {
    if url.is_null() {
        push_ios_diagnostic("url.dispatch null".to_owned());
        return;
    }

    let handler = *OPENED_URL_HANDLER.lock().unwrap();
    let name = unsafe {
        let name: ObjcId = msg_send![url, lastPathComponent];
        if name.is_null() {
            "<no-name>".to_owned()
        } else {
            apple_util::nsstring_to_string(name)
        }
    };
    push_ios_diagnostic(format!(
        "url.dispatch name={name} handler={}",
        handler.is_some()
    ));
    if let Some(handler) = handler {
        // UIKit owns this provider URL; let the application establish its own
        // security-scoped lifetime before the callback returns.
        unsafe { handler(url.cast()) };
    } else {
        enqueue_opened_url(url);
    }
}

unsafe fn enqueue_url_contexts(source: &str, contexts: ObjcId) {
    if contexts.is_null() {
        push_ios_diagnostic(format!("{source} contexts=null"));
        return;
    }
    let all_objects: ObjcId = msg_send![contexts, allObjects];
    let count: usize = msg_send![all_objects, count];
    push_ios_diagnostic(format!("{source} contexts={count}"));
    for index in 0..count {
        let context: ObjcId = msg_send![all_objects, objectAtIndex: index];
        let url: ObjcId = msg_send![context, URL];
        dispatch_opened_url(url);
    }
}

pub fn take_opened_urls() -> Vec<OpenedUrl> {
    OPENED_URLS
        .lock()
        .unwrap()
        .drain(..)
        .map(|(url, access_started)| OpenedUrl {
            url: url as *mut c_void,
            access_started,
        })
        .collect()
}

struct MainThreadState {
    view: *mut Object,
    keymods: KeyMods,
    cur_msg: Option<Message>,
}

struct IosDisplay {
    view: ObjcId,
    // CADisplayLink for OpenGL, MTKView for Metal. Both implement setPaused:.
    frame_driver: ObjcId,
    #[cfg(ios_metal_presenter)]
    use_metal_presenter: bool,
    _textfield_dlg: ObjcId,
    textfield: ObjcId,
    ime_enabled: bool,
    gfx_api: conf::AppleGfxApi,
    frame_pacing_applied: Option<crate::FramePacing>,
    // Measure 60 delivered display-link intervals once per pacing change or resume.
    callback_sample: Option<(u32, f64)>,
    base_content_scale: Option<f64>,

    event_handler: Option<Box<dyn EventHandler>>,
    _gles2: bool,
    f: Option<Box<dyn 'static + FnOnce() -> Box<dyn EventHandler>>>,
    state: Arc<Mutex<MainThreadState>>,
}

impl IosDisplay {
    fn reset_textfield(&mut self) {
        unsafe {
            msg_send_![self.textfield, setText: apple_util::str_to_nsstring("x")];
            let end: ObjcId = msg_send_![self.textfield, endOfDocument];
            let selection: ObjcId = msg_send_![self.textfield,
                textRangeFromPosition:end toPosition:end];
            msg_send_![self.textfield, setSelectedTextRange: selection];
        }
    }

    fn show_keyboard(&mut self, show: bool) {
        unsafe {
            if show {
                self.reset_textfield();
                msg_send_![self.textfield, becomeFirstResponder];
            } else {
                msg_send_![self.textfield, resignFirstResponder];
            }
        }
    }

    fn init_event_handler(&mut self) {
        let f = self.f.take().unwrap();

        if self.gfx_api == AppleGfxApi::OpenGl {
            crate::native::gl::load_gl_funcs(|proc| {
                let name = std::ffi::CString::new(proc).unwrap();

                unsafe { get_proc_address(name.as_ptr() as _) }
            });
        }

        self.event_handler = Some(f());
    }
}

fn get_window_payload(this: &Object) -> &mut IosDisplay {
    unsafe {
        let ptr: *mut c_void = *this.get_ivar("display_ptr");
        &mut *(ptr as *mut IosDisplay)
    }
}

#[derive(Debug)]
enum Message {
    Resize { width: i32, height: i32 },
    Character { character: u32 },
    KeyDown { keycode: KeyCode },
    KeyUp { keycode: KeyCode },
    Request(crate::native::Request),
    Wake,
    Pause,
    Resume,
    Destroy,
}
unsafe impl Send for Message {}

thread_local! {
    static MESSAGES_TX: RefCell<Option<mpsc::Sender<Message>>> = const { RefCell::new(None) };
    // UIKit can resign active before an already queued Resume is delivered.
    static ACTIVE_FRAME_DRIVER: Cell<ObjcId> = const { Cell::new(nil) };
}

fn send_message(message: Message) {
    MESSAGES_TX.with(|tx| {
        let mut tx = tx.borrow_mut();
        tx.as_mut().unwrap().send(message).unwrap();
    })
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CAFrameRateRange {
    minimum: f32,
    maximum: f32,
    preferred: f32,
}

unsafe impl Encode for CAFrameRateRange {
    fn encode() -> Encoding {
        unsafe { Encoding::from_str("{CAFrameRateRange=fff}") }
    }
}

unsafe fn apply_frame_pacing(payload: &mut IosDisplay) {
    let requested = crate::frame_pacing::requested();
    if payload.frame_pacing_applied == Some(requested) {
        return;
    }
    let window: ObjcId = msg_send![payload.view, window];
    let screen: ObjcId = msg_send![window, screen];
    let maximum: isize = msg_send![screen, maximumFramesPerSecond];
    if maximum <= 0 {
        return; // The view hasn't been attached to a screen yet.
    }
    let fps = match requested {
        crate::FramePacing::Target(fps) => (fps.max(1) as isize).min(maximum),
        crate::FramePacing::Unlimited => maximum,
    };
    let driver = payload.frame_driver;
    let supports_range: BOOL =
        msg_send![driver, respondsToSelector: sel!(setPreferredFrameRateRange:)];
    if payload.gfx_api == AppleGfxApi::OpenGl && supports_range == YES {
        let minimum = fps.min(80);
        #[cfg(ios_metal_presenter)]
        let minimum = if payload.use_metal_presenter
            && requested == crate::FramePacing::Target(120)
            && fps == 120
        {
            fps
        } else {
            minimum
        };
        let range = CAFrameRateRange {
            minimum: minimum as f32,
            maximum: fps as f32,
            preferred: fps as f32,
        };
        let () = msg_send![driver, setPreferredFrameRateRange: range];
    } else {
        let () = msg_send![driver, setPreferredFramesPerSecond: fps];
    }
    payload.frame_pacing_applied = Some(requested);
    if payload.gfx_api == AppleGfxApi::OpenGl {
        payload.callback_sample = Some((0, 0.0));
    }
    eprintln!("[frame-pacing] iOS {:?}, screen maximum {maximum} Hz, requested {requested:?}, preferred {fps} FPS", payload.gfx_api);
}

extern "C" fn display_link_did_fire(view: &Object, _: Sel, link: ObjcId) {
    unsafe {
        let payload = get_window_payload(view);
        if let Some((count, start)) = &mut payload.callback_sample {
            if *count == 0 {
                *start = msg_send![link, timestamp];
            }
            if *count == 60 {
                let end: f64 = msg_send![link, timestamp];
                if end > *start {
                    eprintln!(
                        "[frame-pacing] iOS display callbacks {:.1} Hz",
                        60.0 / (end - *start)
                    );
                }
                payload.callback_sample = None;
            } else {
                *count += 1;
            }
        }
        #[cfg(ios_metal_presenter)]
        if payload.use_metal_presenter {
            let scale = f32::from_bits(REQUESTED_DRAWABLE_SCALE.load(Ordering::Relaxed));
            let mut fb = 0;
            let (mut width, mut height) = (0, 0);
            match mq_begin_frame(view, scale, &mut fb, &mut width, &mut height) {
                1 => {
                    DRAWABLE_FRAMEBUFFER.with(|slot| slot.set(Some(fb)));
                    draw_view(view, Some((width, height)));
                    mq_present_frame(view);
                    return;
                }
                0 => return, // Hidden view or all slots are still in flight.
                _ => {
                    payload.use_metal_presenter = false;
                    payload.frame_pacing_applied = None;
                    let () = msg_send![view, bindDrawable];
                    DRAWABLE_FRAMEBUFFER.with(|slot| slot.set(Some(mq_current_gl_framebuffer())));
                }
            }
        }
        let () = msg_send![view, display];
    }
}

pub(crate) fn touch_time_now() -> f64 {
    unsafe {
        let process_info: ObjcId = msg_send![class!(NSProcessInfo), processInfo];
        msg_send![process_info, systemUptime]
    }
}

pub fn define_glk_or_mtk_view(superclass: &Class) -> *const Class {
    let mut decl = ClassDecl::new("QuadView", superclass).unwrap();

    fn on_touch(this: &Object, touches: ObjcId, phase: TouchPhase) {
        unsafe {
            let size: u64 = msg_send![touches, count];
            let enumerator: ObjcId = msg_send![touches, objectEnumerator];
            let payload = get_window_payload(this);

            for _ in 0..size {
                let ios_touch: ObjcId = msg_send![enumerator, nextObject];
                // Use the UITouch pointer as a stable ID instead of loop index
                let touch_id = ios_touch as u64;
                let touch_timestamp: f64 = msg_send![ios_touch, timestamp];
                let mut ios_pos: NSPoint = msg_send![ios_touch, locationInView: this];

                if native_display().lock().unwrap().high_dpi {
                    let main_screen: ObjcId = msg_send![class!(UIScreen), mainScreen];
                    let scale: f64 = msg_send![main_screen, scale];

                    ios_pos.x *= scale;
                    ios_pos.y *= scale;
                } else {
                    let content_scale_factor: f64 = payload
                        .base_content_scale
                        .unwrap_or_else(|| msg_send![this, contentScaleFactor]);
                    ios_pos.x *= content_scale_factor;
                    ios_pos.y *= content_scale_factor;
                }

                let x = ios_pos.x as f32;
                let y = ios_pos.y as f32;
                {
                    let mut display = native_display().lock().unwrap();
                    display
                        .pending_touch_events
                        .push(crate::window::TouchEvent {
                            phase,
                            id: touch_id,
                            time: touch_timestamp,
                            x,
                            y,
                        });
                    if phase == TouchPhase::Started {
                        display.touch_start_times.insert(touch_id, touch_timestamp);
                        display
                            .pending_touch_starts
                            .push(crate::window::TouchStart {
                                id: touch_id,
                                time: touch_timestamp,
                                x,
                                y,
                            });
                    }
                }
                if let Some(ref mut event_handler) = payload.event_handler {
                    event_handler.touch_event(phase, touch_id, x, y);
                }
                if matches!(phase, TouchPhase::Ended | TouchPhase::Cancelled) {
                    native_display()
                        .lock()
                        .unwrap()
                        .touch_start_times
                        .remove(&touch_id);
                }
            }
            let blocking_event_loop = native_display().lock().unwrap().blocking_event_loop;
            if blocking_event_loop {
                send_message(Message::Wake);
            }
        }
    }
    extern "C" fn touches_began(this: &Object, _: Sel, touches: ObjcId, _: ObjcId) {
        on_touch(this, touches, TouchPhase::Started);
    }

    extern "C" fn touches_moved(this: &Object, _: Sel, touches: ObjcId, _: ObjcId) {
        on_touch(this, touches, TouchPhase::Moved);
    }

    extern "C" fn touches_ended(this: &Object, _: Sel, touches: ObjcId, _: ObjcId) {
        on_touch(this, touches, TouchPhase::Ended);
    }

    extern "C" fn touches_canceled(this: &Object, _: Sel, touches: ObjcId, _: ObjcId) {
        on_touch(this, touches, TouchPhase::Cancelled);
    }

    extern "C" fn process_message(this: &Object, _: Sel, _: ObjcId) {
        let payload = get_window_payload(this);
        let msg = payload.state.lock().unwrap().cur_msg.take().unwrap();
        match msg {
            Message::Pause => {
                if let Some(handler) = payload.event_handler.as_mut() {
                    handler.window_minimized_event();
                }
            }
            Message::Resume => {
                {
                    let mut display = native_display().lock().unwrap();
                    display.pending_touch_events.clear();
                    display.pending_touch_starts.clear();
                    display.touch_start_times.clear();
                }
                payload.state.lock().unwrap().keymods = KeyMods::default();
                if let Some(handler) = payload.event_handler.as_mut() {
                    handler.window_restored_event();
                }
                payload.frame_pacing_applied = None;
                payload.callback_sample = None;
                if ACTIVE_FRAME_DRIVER.with(Cell::get) == payload.frame_driver {
                    // Restore the saved request before the first GL display-link tick.
                    // MTKView reapplies it in its native draw, after MetalKit resumes.
                    unsafe {
                        if payload.gfx_api == AppleGfxApi::OpenGl {
                            apply_frame_pacing(payload);
                        }
                        let () = msg_send![payload.frame_driver, setPaused: NO];
                    }
                }
            }
            Message::Destroy => {
                ACTIVE_FRAME_DRIVER.with(|active| active.set(nil));
                unsafe {
                    let () = msg_send![payload.frame_driver, setPaused: YES];
                    if payload.gfx_api == AppleGfxApi::OpenGl {
                        let () = msg_send![payload.frame_driver, invalidate];
                    }
                }
            }
            Message::Wake => {}
            Message::Request(request) => {
                use crate::native::Request::*;

                match request {
                    ShowKeyboard(show) => payload.show_keyboard(show),
                    SetImeEnabled(enabled) => {
                        payload.ime_enabled = enabled;
                        if !enabled {
                            payload.reset_textfield();
                            window::push_ime_event(ImeEvent::End);
                        }
                    }
                    ScheduleUpdate => {
                        // Active native views already receive continuous display callbacks.
                    }
                    SetImePosition { .. } => {
                        // IME position control is not applicable on iOS.
                    }
                    _ => {}
                }
            }
            Message::Character { character } => {
                if let Some(character) = char::from_u32(character) {
                    if let Some(ref mut event_handler) = payload.event_handler {
                        event_handler.char_event(character, Default::default(), false);
                    }
                }
            }
            Message::KeyDown { keycode } => {
                let mut state = payload.state.lock().unwrap();
                match keycode {
                    KeyCode::LeftShift | KeyCode::RightShift => state.keymods.shift = true,
                    KeyCode::LeftControl | KeyCode::RightControl => state.keymods.ctrl = true,
                    KeyCode::LeftAlt | KeyCode::RightAlt => state.keymods.alt = true,
                    KeyCode::LeftSuper | KeyCode::RightSuper => state.keymods.logo = true,
                    _ => {}
                }
                if let Some(ref mut event_handler) = payload.event_handler {
                    event_handler.key_down_event(keycode, state.keymods, false);
                }
            }
            Message::KeyUp { keycode } => {
                let mut state = payload.state.lock().unwrap();
                match keycode {
                    KeyCode::LeftShift | KeyCode::RightShift => state.keymods.shift = false,
                    KeyCode::LeftControl | KeyCode::RightControl => state.keymods.ctrl = false,
                    KeyCode::LeftAlt | KeyCode::RightAlt => state.keymods.alt = false,
                    KeyCode::LeftSuper | KeyCode::RightSuper => state.keymods.logo = false,
                    _ => {}
                }
                if let Some(ref mut event_handler) = payload.event_handler {
                    event_handler.key_up_event(keycode, state.keymods);
                }
            }
            Message::Resize { width, height } => {
                if let Some(ref mut event_handler) = payload.event_handler {
                    event_handler.resize_event(width as _, height as _);
                }
            }
        }
    }

    unsafe {
        decl.add_method(sel!(isOpaque), yes as extern "C" fn(&Object, Sel) -> BOOL);
        if superclass == class!(GLKView) {
            decl.add_method(
                sel!(displayLinkDidFire:),
                display_link_did_fire as extern "C" fn(&Object, Sel, ObjcId),
            );
        }
        decl.add_method(
            sel!(touchesBegan: withEvent:),
            touches_began as extern "C" fn(&Object, Sel, ObjcId, ObjcId),
        );
        decl.add_method(
            sel!(touchesMoved: withEvent:),
            touches_moved as extern "C" fn(&Object, Sel, ObjcId, ObjcId),
        );
        decl.add_method(
            sel!(touchesEnded: withEvent:),
            touches_ended as extern "C" fn(&Object, Sel, ObjcId, ObjcId),
        );
        decl.add_method(
            sel!(touchesCancelled: withEvent:),
            touches_canceled as extern "C" fn(&Object, Sel, ObjcId, ObjcId),
        );
        decl.add_method(
            sel!(processMessage:),
            process_message as extern "C" fn(&Object, Sel, ObjcId),
        );
    }

    decl.add_ivar::<*mut c_void>("display_ptr");
    decl.register()
}

unsafe fn get_proc_address(name: *const u8) -> Option<unsafe extern "C" fn()> {
    mod libc {
        use std::ffi::{c_char, c_int, c_void};

        pub const RTLD_LAZY: c_int = 1;
        extern "C" {
            pub fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
            pub fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        }
    }
    static mut OPENGL: *mut std::ffi::c_void = std::ptr::null_mut();

    if OPENGL.is_null() {
        OPENGL = libc::dlopen(
            b"/System/Library/Frameworks/OpenGLES.framework/OpenGLES\0".as_ptr() as _,
            libc::RTLD_LAZY,
        );
    }

    assert!(!OPENGL.is_null());

    let symbol = libc::dlsym(OPENGL, name as _);
    if symbol.is_null() {
        return None;
    }
    Some(unsafe { std::mem::transmute_copy(&symbol) })
}

fn draw_view(this: &Object, shared_size: Option<(i32, i32)>) {
    let payload = get_window_payload(this);
    if payload.event_handler.is_none() {
        payload.init_event_handler();
    }

    let main_screen: ObjcId = unsafe { msg_send![class!(UIScreen), mainScreen] };
    let screen_rect: NSRect = unsafe { msg_send![payload.view, bounds] };
    let high_dpi = native_display().lock().unwrap().high_dpi;

    let content_scale: f64 = unsafe { msg_send![payload.view, contentScaleFactor] };
    let layout_scale: f64 = if high_dpi {
        unsafe { msg_send![main_screen, scale] }
    } else {
        payload.base_content_scale.unwrap_or(content_scale)
    };
    let screen_width = (screen_rect.size.width * layout_scale).round() as i32;
    let screen_height = (screen_rect.size.height * layout_scale).round() as i32;
    let scale = f64::from(f32::from_bits(
        REQUESTED_DRAWABLE_SCALE.load(Ordering::Relaxed),
    ));
    let mut buffer = shared_size.filter(|size| *size != (screen_width, screen_height));
    if shared_size.is_none()
        && payload.gfx_api == AppleGfxApi::OpenGl
        && (scale != 1.0 || payload.base_content_scale.is_some())
    {
        payload.base_content_scale = Some(layout_scale);
        let shortest = screen_rect.size.width.min(screen_rect.size.height);
        if shortest <= 0.0 {
            return;
        }
        let desired = (layout_scale * scale).max(1.0 / shortest);
        unsafe {
            if (content_scale - desired).abs() > 0.00001 {
                msg_send_![payload.view, setContentScaleFactor: desired];
                msg_send_![payload.view, deleteDrawable];
                msg_send_![payload.view, bindDrawable];
            }
            let w: isize = msg_send![payload.view, drawableWidth];
            let h: isize = msg_send![payload.view, drawableHeight];
            if w <= 0 || h <= 0 {
                return;
            }
            buffer =
                Some((w as i32, h as i32)).filter(|size| *size != (screen_width, screen_height));
            // GLKit owns this FBO and can replace its name on resize or resume.
            let mut fb = 0;
            crate::gl::glGetIntegerv(crate::gl::GL_FRAMEBUFFER_BINDING, &mut fb);
            DRAWABLE_FRAMEBUFFER.with(|slot| slot.set(Some(fb as u32)));
        }
    }
    let resized = {
        let mut d = native_display().lock().unwrap();
        let resized = (d.screen_width, d.screen_height) != (screen_width, screen_height);
        d.screen_width = screen_width;
        d.screen_height = screen_height;
        d.drawable_size = buffer;
        resized
    };
    if resized {
        send_message(Message::Resize {
            width: screen_width,
            height: screen_height,
        });
    }

    if let Some(ref mut event_handler) = payload.event_handler {
        event_handler.update();
        event_handler.draw();
        let mut display = native_display().lock().unwrap();
        display.pending_touch_starts.clear();
        display.pending_touch_events.clear();
    }
    // Apply policy changes published by this update before UIKit schedules
    // the next display callback. GL-backed handler construction stays in
    // this native draw callback, where GLK has made its context current.
    unsafe { apply_frame_pacing(payload) };
}

pub fn define_glk_or_mtk_view_dlg(superclass: &Class) -> *const Class {
    let mut decl = ClassDecl::new("QuadViewDlg", superclass).unwrap();

    extern "C" fn draw_in_rect(this: &Object, _: Sel, _: ObjcId, _: NSRect) {
        #[cfg(ios_metal_presenter)]
        if get_window_payload(this).use_metal_presenter {
            return;
        }
        draw_view(this, None);
    }
    extern "C" fn draw_in_mtk_view(this: &Object, _: Sel, _: ObjcId) {
        draw_view(this, None);
    }

    unsafe {
        decl.add_method(
            sel!(glkView: drawInRect:),
            draw_in_rect as extern "C" fn(&Object, Sel, ObjcId, NSRect),
        );

        decl.add_method(
            sel!(drawInMTKView:),
            draw_in_mtk_view as extern "C" fn(&Object, Sel, ObjcId),
        );
    }

    decl.add_ivar::<*mut c_void>("display_ptr");
    decl.register()
}

// metal or opengl view and the objects required to collect all the window events
struct View {
    view: ObjcId,
    view_dlg: ObjcId,
    view_ctrl: ObjcId,
    // this view failed to create gles3 context, but succeeded with gles2
    _gles2: bool,
}

unsafe fn create_opengl_view(screen_rect: NSRect, _sample_count: i32, high_dpi: bool) -> View {
    let glk_view_obj: ObjcId = msg_send![define_glk_or_mtk_view(class!(GLKView)), alloc];
    let glk_view_obj: ObjcId = msg_send![glk_view_obj, initWithFrame: screen_rect];

    let glk_view_dlg_obj: ObjcId = msg_send![define_glk_or_mtk_view_dlg(class!(NSObject)), alloc];
    let glk_view_dlg_obj: ObjcId = msg_send![glk_view_dlg_obj, init];

    let eagl_context_obj: ObjcId = msg_send![class!(EAGLContext), alloc];
    let mut eagl_context_obj: ObjcId = msg_send![eagl_context_obj, initWithAPI: 3];
    let mut gles2 = false;
    if eagl_context_obj.is_null() {
        eagl_context_obj = msg_send![eagl_context_obj, initWithAPI: 2];
        gles2 = true;
    }

    msg_send_![
        glk_view_obj,
        setDrawableColorFormat: frameworks::GLKViewDrawableColorFormatRGBA8888
    ];
    msg_send_![
        glk_view_obj,
        setDrawableDepthFormat: frameworks::GLKViewDrawableDepthFormat::Format24 as i32
    ];
    msg_send_![
        glk_view_obj,
        setDrawableStencilFormat: frameworks::GLKViewDrawableStencilFormat::FormatNone as i32
    ];
    msg_send_![glk_view_obj, setContext: eagl_context_obj];

    msg_send_![glk_view_obj, setDelegate: glk_view_dlg_obj];
    msg_send_![glk_view_obj, setEnableSetNeedsDisplay: NO];
    msg_send_![glk_view_obj, setUserInteractionEnabled: YES];
    msg_send_![glk_view_obj, setMultipleTouchEnabled: YES];
    if high_dpi {
        let main_screen: ObjcId = msg_send![class!(UIScreen), mainScreen];
        let scale: f64 = msg_send![main_screen, scale];

        msg_send_![glk_view_obj, setContentScaleFactor: scale];
    } else {
        msg_send_![glk_view_obj, setContentScaleFactor: 1.0];
    }

    let view_ctrl_obj: ObjcId = msg_send![define_glk_view_controller(), alloc];
    let view_ctrl_obj: ObjcId = msg_send![view_ctrl_obj, init];

    msg_send_![view_ctrl_obj, setView: glk_view_obj];

    View {
        view: glk_view_obj,
        view_dlg: glk_view_dlg_obj,
        view_ctrl: view_ctrl_obj,
        _gles2: gles2,
    }
}

unsafe fn create_metal_view(screen_rect: NSRect, _sample_count: i32, _high_dpi: bool) -> View {
    let mtk_view_obj: ObjcId = msg_send![define_glk_or_mtk_view(class!(MTKView)), alloc];
    let mtk_view_obj: ObjcId = msg_send![mtk_view_obj, initWithFrame: screen_rect];

    let mtk_view_dlg_obj: ObjcId = msg_send![define_glk_or_mtk_view_dlg(class!(NSObject)), alloc];
    let mtk_view_dlg_obj: ObjcId = msg_send![mtk_view_dlg_obj, init];

    let view_ctrl_obj: ObjcId = msg_send![define_view_controller(), alloc];
    let view_ctrl_obj: ObjcId = msg_send![view_ctrl_obj, init];

    msg_send_![view_ctrl_obj, setView: mtk_view_obj];

    msg_send_![mtk_view_obj, setEnableSetNeedsDisplay: NO];
    msg_send_![mtk_view_obj, setPaused: YES];
    msg_send_![mtk_view_obj, setPreferredFramesPerSecond: 60];
    msg_send_![mtk_view_obj, setDelegate: mtk_view_dlg_obj];
    let device = MTLCreateSystemDefaultDevice();
    msg_send_![mtk_view_obj, setDevice: device];
    msg_send_![mtk_view_obj, setUserInteractionEnabled: YES];
    msg_send_![mtk_view_obj, setMultipleTouchEnabled: YES];

    View {
        view: mtk_view_obj,
        view_dlg: mtk_view_dlg_obj,
        view_ctrl: view_ctrl_obj,

        _gles2: false,
    }
}

struct IosClipboard;
impl crate::native::Clipboard for IosClipboard {
    fn get(&mut self) -> Option<String> {
        None
    }
    fn set(&mut self, _data: &str) {}
}

fn define_view_controller() -> *const Class {
    let superclass = class!(UIViewController);
    let mut decl = ClassDecl::new("QuadViewController", superclass).unwrap();

    extern "C" fn prefers_status_bar_hidden(_: &Object, _: Sel) -> BOOL {
        YES
    }

    extern "C" fn prefers_home_indicator_auto_hidden(_: &Object, _: Sel) -> BOOL {
        YES
    }

    extern "C" fn should_autorotate(_: &Object, _: Sel) -> BOOL {
        YES
    }

    unsafe {
        decl.add_method(
            sel!(prefersStatusBarHidden),
            prefers_status_bar_hidden as extern "C" fn(&Object, Sel) -> BOOL,
        );
        decl.add_method(
            sel!(prefersHomeIndicatorAutoHidden),
            prefers_home_indicator_auto_hidden as extern "C" fn(&Object, Sel) -> BOOL,
        );
        decl.add_method(
            sel!(shouldAutorotate),
            should_autorotate as extern "C" fn(&Object, Sel) -> BOOL,
        );
    }

    decl.register()
}

fn define_glk_view_controller() -> *const Class {
    // GLKViewController would start a second, independently paced render loop.
    let superclass = class!(UIViewController);
    let mut decl = ClassDecl::new("QuadGLKViewController", superclass).unwrap();

    extern "C" fn prefers_status_bar_hidden(_: &Object, _: Sel) -> BOOL {
        YES
    }

    extern "C" fn prefers_home_indicator_auto_hidden(_: &Object, _: Sel) -> BOOL {
        YES
    }

    extern "C" fn should_autorotate(_: &Object, _: Sel) -> BOOL {
        YES
    }

    extern "C" fn preferred_screen_edges_deferring_system_gestures(_: &Object, _: Sel) -> i32 {
        15
    }

    unsafe {
        decl.add_method(
            sel!(prefersStatusBarHidden),
            prefers_status_bar_hidden as extern "C" fn(&Object, Sel) -> BOOL,
        );
        decl.add_method(
            sel!(prefersHomeIndicatorAutoHidden),
            prefers_home_indicator_auto_hidden as extern "C" fn(&Object, Sel) -> BOOL,
        );
        decl.add_method(
            sel!(shouldAutorotate),
            should_autorotate as extern "C" fn(&Object, Sel) -> BOOL,
        );
        decl.add_method(
            sel!(preferredScreenEdgesDeferringSystemGestures),
            preferred_screen_edges_deferring_system_gestures as extern "C" fn(&Object, Sel) -> i32,
        );
    }

    decl.register()
}

unsafe fn initialize_ios_display(window_obj: ObjcId, screen_rect: NSRect) -> bool {
    let Some((f, conf)) = RUN_ARGS.take() else {
        return false;
    };

    let main_screen: ObjcId = msg_send![class!(UIScreen), mainScreen];

    let (_, _) = if conf.high_dpi {
        let scale: f64 = msg_send![main_screen, scale];

        (
            (screen_rect.size.width * scale) as i32,
            (screen_rect.size.height * scale) as i32,
        )
    } else {
        (
            screen_rect.size.width as i32,
            screen_rect.size.height as i32,
        )
    };

    let view = match conf.platform.apple_gfx_api {
        AppleGfxApi::OpenGl => create_opengl_view(screen_rect, conf.sample_count, conf.high_dpi),
        AppleGfxApi::Metal => create_metal_view(screen_rect, conf.sample_count, conf.high_dpi),
    };

    let (textfield_dlg, textfield) = {
        let textfield_dlg = msg_send_![msg_send_![define_textfield_dlg(), alloc], init];
        let textfield = msg_send_![
                    msg_send_![class!(UITextField), alloc],
                    initWithFrame:NSRect::new(-100.0, -100.0, 1.0, 1.0)];
        msg_send_![textfield, setAutocapitalizationType:0]; // UITextAutocapitalizationTypeNone
        msg_send_![textfield, setAutocorrectionType:1]; // UITextAutocorrectionTypeNo
        msg_send_![textfield, setSpellCheckingType:1]; // UITextSpellCheckingTypeNo
        msg_send_![textfield, setDelegate: textfield_dlg];
        // A hidden view cannot become first responder; keep this field off-screen instead.
        // UIControlEventEditingChanged reports both marked-text updates and commits.
        msg_send_![textfield, addTarget:textfield_dlg
                           action:sel!(textFieldDidChange:)
                           forControlEvents:1u64 << 17]; // UIControlEventEditingChanged
                                                         // to make backspace work - with empty text there is no event on text removal
        msg_send_![textfield, setText: apple_util::str_to_nsstring("x")];
        msg_send_![view.view, addSubview: textfield];

        let notification_center = msg_send_![class!(NSNotificationCenter), defaultCenter];
        msg_send_![notification_center, addObserver:textfield_dlg
                           selector:sel!(keyboardWasShown:)
                           name:UIKeyboardDidShowNotification object:nil];
        msg_send_![notification_center, addObserver:textfield_dlg
                           selector:sel!(keyboardWillBeHidden:)
                           name:UIKeyboardWillHideNotification object:nil];
        msg_send_![notification_center, addObserver:textfield_dlg
                           selector:sel!(keyboardDidChangeFrame:)
                           name:UIKeyboardDidChangeFrameNotification object:nil];
        (textfield_dlg, textfield)
    };

    let (tx, rx) = std::sync::mpsc::channel();
    let native_requests_tx = tx.clone();

    MESSAGES_TX.with(move |messages_tx| *messages_tx.borrow_mut() = Some(tx));

    let clipboard = Box::new(IosClipboard);
    let native_requests = Box::new(move |request| {
        native_requests_tx.send(Message::Request(request)).unwrap();
    });
    crate::set_display(NativeDisplayData {
        high_dpi: conf.high_dpi,
        gfx_api: conf.platform.apple_gfx_api,
        blocking_event_loop: conf.platform.blocking_event_loop,
        view: view.view,
        ..NativeDisplayData::new(
            conf.window_width,
            conf.window_height,
            native_requests,
            clipboard,
        )
    });

    let state_original = Arc::new(Mutex::new(MainThreadState {
        view: view.view,
        keymods: KeyMods {
            shift: false,
            ctrl: false,
            alt: false,
            logo: false,
        },
        cur_msg: None,
    }));

    let frame_driver = if conf.platform.apple_gfx_api == AppleGfxApi::OpenGl {
        let bundle: ObjcId = msg_send![class!(NSBundle), mainBundle];
        let key = apple_util::str_to_nsstring("CADisableMinimumFrameDurationOnPhone");
        let value: ObjcId = msg_send![bundle, objectForInfoDictionaryKey: key];
        // Property-list booleans bridge to the CFBoolean singletons.
        eprintln!(
            "[frame-pacing] iOS installed bundle high-refresh opt-in: {}",
            value == kCFBooleanTrue
        );
        let screen: ObjcId = msg_send![window_obj, screen];
        let tick = sel!(displayLinkDidFire:);
        let mut link: ObjcId = msg_send![screen, displayLinkWithTarget: view.view selector: tick];
        if link.is_null() {
            link =
                msg_send![class!(CADisplayLink), displayLinkWithTarget: view.view selector: tick];
        }
        let () = msg_send![link, setPaused: YES];
        let run_loop: ObjcId = msg_send![class!(NSRunLoop), mainRunLoop];
        // The run loop retains the link until invalidate. Track touches in common modes.
        let () = msg_send![link, addToRunLoop: run_loop forMode: NSRunLoopCommonModes];
        link
    } else {
        view.view
    };

    let payload = Box::new(IosDisplay {
        view: view.view,
        frame_driver,
        #[cfg(ios_metal_presenter)]
        use_metal_presenter: conf.platform.apple_gfx_api == AppleGfxApi::OpenGl
            && mq_supports_presenter(window_obj) != 0,
        textfield,
        ime_enabled: false,
        _textfield_dlg: textfield_dlg,
        gfx_api: conf.platform.apple_gfx_api,
        frame_pacing_applied: None,
        callback_sample: None,
        base_content_scale: None,

        f: Some(Box::new(f)),
        event_handler: None,
        _gles2: view._gles2,
        state: state_original.clone(),
    });
    let payload_ptr = Box::into_raw(payload) as *mut std::ffi::c_void;

    (*view.view).set_ivar("display_ptr", payload_ptr);
    (*view.view_dlg).set_ivar("display_ptr", payload_ptr);
    (*textfield_dlg).set_ivar("display_ptr", payload_ptr);

    msg_send_![window_obj, setRootViewController: view.view_ctrl];
    msg_send_![window_obj, makeKeyAndVisible];
    msg_send_![view.view_ctrl, setNeedsStatusBarAppearanceUpdate];

    struct SendHack<F>(F);
    unsafe impl<F> Send for SendHack<F> {}

    let state = SendHack(state_original.clone());
    thread::spawn(move || {
        let state = state.0;
        while let Ok(message) = rx.recv() {
            let destroying = matches!(message, Message::Destroy);
            let view = {
                let mut state = state.lock().unwrap();
                state.cur_msg = Some(message);
                state.view
            };
            msg_send_![&*view, performSelectorOnMainThread:sel!(processMessage:) withObject:nil waitUntilDone:YES];
            if destroying {
                break;
            }
        }
    });
    true
}

fn ios_did_become_active() {
    push_ios_diagnostic("lifecycle.didBecomeActive".to_owned());
    let mut display = native_display().lock().unwrap();
    display.ios_resume_generation = display.ios_resume_generation.wrapping_add(1);
    let view = display.view;
    drop(display);

    let driver = unsafe { get_window_payload(&*view).frame_driver };
    ACTIVE_FRAME_DRIVER.with(|active| active.set(driver));
    send_message(Message::Resume);
}

fn ios_will_resign_active() {
    // Stop GPU submissions synchronously even if the message pump is busy.
    ACTIVE_FRAME_DRIVER.with(|active| {
        let driver = active.replace(nil);
        if !driver.is_null() {
            unsafe {
                let () = msg_send![driver, setPaused: YES];
            }
        }
    });
    push_ios_diagnostic("lifecycle.willResignActive".to_owned());
    send_message(Message::Pause);
}

pub fn define_scene_delegate() -> *const Class {
    let superclass = class!(UIResponder);
    let mut decl = ClassDecl::new("NSSceneDelegate", superclass).unwrap();
    let window_scene_protocol = Protocol::get("UIWindowSceneDelegate").unwrap();
    decl.add_protocol(window_scene_protocol);

    extern "C" fn scene_will_connect_to_session(
        this: &mut Object,
        _: Sel,
        scene: ObjcId,
        _: ObjcId,
        connection_options: ObjcId,
    ) {
        unsafe {
            let contexts: ObjcId = msg_send![connection_options, URLContexts];
            enqueue_url_contexts("scene.willConnect", contexts);

            let window_obj: ObjcId = msg_send![class!(UIWindow), alloc];
            let window_obj: ObjcId = msg_send![window_obj, initWithWindowScene: scene];
            if window_obj.is_null() {
                eprintln!("[miniquad] iOS Scene error: initWithWindowScene: returned null");
                return;
            }
            this.set_ivar("window", window_obj);

            let screen: ObjcId = msg_send![scene, screen];
            let screen_rect: NSRect = msg_send![screen, bounds];
            if !initialize_ios_display(window_obj, screen_rect) {
                eprintln!(
                    "[miniquad] iOS Scene error: display initialization failed for scene window"
                );
                msg_send_![window_obj, release];
                this.set_ivar("window", std::ptr::null_mut::<Object>());
            }
        }
    }

    extern "C" fn scene_open_url_contexts(_: &Object, _: Sel, _: ObjcId, contexts: ObjcId) {
        unsafe {
            enqueue_url_contexts("scene.openURLContexts", contexts);
        }
    }

    extern "C" fn scene_did_become_active(_: &Object, _: Sel, _: ObjcId) {
        ios_did_become_active();
    }

    extern "C" fn scene_will_resign_active(_: &Object, _: Sel, _: ObjcId) {
        ios_will_resign_active();
    }

    decl.add_ivar::<ObjcId>("window");
    unsafe {
        decl.add_method(
            sel!(scene:willConnectToSession:options:),
            scene_will_connect_to_session
                as extern "C" fn(&mut Object, Sel, ObjcId, ObjcId, ObjcId),
        );
        decl.add_method(
            sel!(scene:openURLContexts:),
            scene_open_url_contexts as extern "C" fn(&Object, Sel, ObjcId, ObjcId),
        );
        decl.add_method(
            sel!(sceneDidBecomeActive:),
            scene_did_become_active as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(sceneWillResignActive:),
            scene_will_resign_active as extern "C" fn(&Object, Sel, ObjcId),
        );
    }
    decl.register()
}

pub fn define_app_delegate() -> *const Class {
    let superclass = class!(NSObject);
    let mut decl = ClassDecl::new("NSAppDelegate", superclass).unwrap();

    extern "C" fn did_finish_launching_with_options(
        _: &Object,
        _: Sel,
        _: ObjcId,
        launch_options: ObjcId,
    ) -> BOOL {
        unsafe {
            let main_bundle: ObjcId = msg_send![class!(NSBundle), mainBundle];
            let scene_manifest: ObjcId = msg_send![
                main_bundle,
                objectForInfoDictionaryKey: apple_util::str_to_nsstring("UIApplicationSceneManifest")
            ];
            let launch_url: ObjcId = if launch_options.is_null() {
                std::ptr::null_mut()
            } else {
                msg_send![launch_options, objectForKey: UIApplicationLaunchOptionsURLKey]
            };
            push_ios_diagnostic(format!(
                "app.didFinish sceneManifest={} launchURL={}",
                !scene_manifest.is_null(),
                !launch_url.is_null()
            ));
            if !scene_manifest.is_null() {
                return YES;
            }

            let main_screen: ObjcId = msg_send![class!(UIScreen), mainScreen];
            let screen_rect: NSRect = msg_send![main_screen, bounds];
            let window_obj: ObjcId = msg_send![class!(UIWindow), alloc];
            let window_obj: ObjcId = msg_send![window_obj, initWithFrame: screen_rect];

            dispatch_opened_url(launch_url);
            initialize_ios_display(window_obj, screen_rect);
        }
        YES
    }

    extern "C" fn application_did_become_active(_: &Object, _: Sel, _: ObjcId) {
        ios_did_become_active();
    }

    extern "C" fn application_will_resign_active(_: &Object, _: Sel, _: ObjcId) {
        ios_will_resign_active();
    }

    extern "C" fn application_open_url(
        _: &Object,
        _: Sel,
        _: ObjcId,
        url: ObjcId,
        _: ObjcId,
    ) -> BOOL {
        push_ios_diagnostic("app.openURL.options".to_owned());
        dispatch_opened_url(url);
        if url.is_null() {
            NO
        } else {
            YES
        }
    }

    extern "C" fn application_open_url_legacy(
        _: &Object,
        _: Sel,
        _: ObjcId,
        url: ObjcId,
        _: ObjcId,
        _: ObjcId,
    ) -> BOOL {
        push_ios_diagnostic("app.openURL.legacy".to_owned());
        dispatch_opened_url(url);
        if url.is_null() {
            NO
        } else {
            YES
        }
    }

    unsafe {
        decl.add_method(
            sel!(application: didFinishLaunchingWithOptions:),
            did_finish_launching_with_options
                as extern "C" fn(&Object, Sel, ObjcId, ObjcId) -> BOOL,
        );
        decl.add_method(
            sel!(applicationDidBecomeActive:),
            application_did_become_active as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(applicationWillResignActive:),
            application_will_resign_active as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(application: openURL: options:),
            application_open_url as extern "C" fn(&Object, Sel, ObjcId, ObjcId, ObjcId) -> BOOL,
        );
        decl.add_method(
            sel!(application: openURL: sourceApplication: annotation:),
            application_open_url_legacy
                as extern "C" fn(&Object, Sel, ObjcId, ObjcId, ObjcId, ObjcId) -> BOOL,
        );
    }
    decl.register()
}

fn define_textfield_dlg() -> *const Class {
    let superclass = class!(NSObject);
    let mut decl = ClassDecl::new("NSTexfieldDlg", superclass).unwrap();

    // those 3 callbacks are for resizing the canvas when keyboard is opened
    // which is not currenlty supported by miniquad
    extern "C" fn keyboard_was_shown(_: &Object, _: Sel, _notif: ObjcId) {}
    extern "C" fn keyboard_will_be_hidden(this: &Object, _: Sel, _notif: ObjcId) {
        let payload = get_window_payload(this);
        payload.reset_textfield();
        window::push_ime_event(ImeEvent::End);
    }
    extern "C" fn keyboard_did_change_frame(_: &Object, _: Sel, _notif: ObjcId) {}

    fn utf16_cursor_to_utf8(text: &str, cursor: usize) -> usize {
        let mut utf16_offset = 0;
        for (byte_offset, character) in text.char_indices() {
            if utf16_offset >= cursor {
                return byte_offset;
            }
            let next = utf16_offset + character.len_utf16();
            if next > cursor {
                return byte_offset;
            }
            utf16_offset = next;
        }
        text.len()
    }

    fn send_committed_text(text: &str) {
        for character in text.chars() {
            match character {
                '\n' | '\r' => {
                    send_message(Message::KeyDown {
                        keycode: KeyCode::Enter,
                    });
                    send_message(Message::KeyUp {
                        keycode: KeyCode::Enter,
                    });
                }
                ' ' => {
                    send_message(Message::Character {
                        character: character as u32,
                    });
                    send_message(Message::KeyDown {
                        keycode: KeyCode::Space,
                    });
                    send_message(Message::KeyUp {
                        keycode: KeyCode::Space,
                    });
                }
                character if character >= ' ' => send_message(Message::Character {
                    character: character as u32,
                }),
                _ => {}
            }
        }
    }

    extern "C" fn text_field_did_change(this: &Object, _: Sel, textfield: ObjcId) {
        unsafe {
            let payload = get_window_payload(this);
            if !payload.ime_enabled {
                return;
            }

            let marked: ObjcId = msg_send![textfield, markedTextRange];
            if marked != nil {
                let value: ObjcId = msg_send![textfield, textInRange: marked];
                let text = apple_util::nsstring_to_string(value);
                let selected: ObjcId = msg_send![textfield, selectedTextRange];
                let cursor = if selected == nil {
                    None
                } else {
                    let marked_start: ObjcId = msg_send![marked, start];
                    let selected_start: ObjcId = msg_send![selected, start];
                    let cursor: i64 = msg_send![textfield,
                        offsetFromPosition:marked_start toPosition:selected_start];
                    (cursor >= 0).then(|| utf16_cursor_to_utf8(&text, cursor as usize))
                };
                if text.is_empty() {
                    window::push_ime_event(ImeEvent::End);
                } else {
                    window::push_ime_event(ImeEvent::Preedit { text, cursor });
                }
                return;
            }

            let value: ObjcId = msg_send![textfield, text];
            let value = apple_util::nsstring_to_string(value);
            let committed = value.strip_prefix('x').unwrap_or(&value);
            send_committed_text(committed);
            payload.reset_textfield();
            window::push_ime_event(ImeEvent::End);
        }
    }

    extern "C" fn should_change_characters_in_range(
        this: &Object,
        _: Sel,
        textfield: ObjcId,
        _range: NSRange,
        string: ObjcId,
    ) -> BOOL {
        unsafe {
            if !get_window_payload(this).ime_enabled {
                return NO;
            }
            let len: u64 = msg_send![string, length];
            let marked: ObjcId = msg_send![textfield, markedTextRange];
            if len == 0 && marked == nil {
                send_message(Message::KeyDown {
                    keycode: KeyCode::Backspace,
                });
                send_message(Message::KeyUp {
                    keycode: KeyCode::Backspace,
                });
                return NO;
            }
        }
        YES
    }

    extern "C" fn text_field_should_return(this: &Object, _: Sel, _: ObjcId) -> BOOL {
        if get_window_payload(this).ime_enabled {
            send_committed_text("\n");
            window::push_ime_event(ImeEvent::End);
        }
        NO
    }

    unsafe {
        decl.add_method(
            sel!(keyboardWasShown:),
            keyboard_was_shown as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(keyboardWillBeHidden:),
            keyboard_will_be_hidden as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(keyboardDidChangeFrame:),
            keyboard_did_change_frame as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(textFieldDidChange:),
            text_field_did_change as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(textField: shouldChangeCharactersInRange: replacementString:),
            should_change_characters_in_range
                as extern "C" fn(&Object, Sel, ObjcId, NSRange, ObjcId) -> BOOL,
        );
        decl.add_method(
            sel!(textFieldShouldReturn:),
            text_field_should_return as extern "C" fn(&Object, Sel, ObjcId) -> BOOL,
        );
    }
    decl.add_ivar::<*mut c_void>("display_ptr");
    decl.register()
}

pub fn log(message: &str) {
    let nsstring = apple_util::str_to_nsstring(message);
    let _: () = unsafe { frameworks::NSLog(nsstring) };
}

pub fn load_file<F: Fn(crate::fs::Response) + 'static>(path: &str, on_loaded: F) {
    let path = std::path::Path::new(&path);
    let path_without_extension = path.with_extension("");
    let path_without_extension = path_without_extension.to_str().unwrap();
    let extension = path.extension().unwrap_or_default().to_str().unwrap();

    unsafe {
        let nsstring = apple_util::str_to_nsstring(&format!(
            "loading: {} {}",
            path_without_extension, extension
        ));
        let _: () = frameworks::NSLog(nsstring);

        let main_bundle: ObjcId = msg_send![class!(NSBundle), mainBundle];
        let resource = apple_util::str_to_nsstring(path_without_extension);
        let type_ = apple_util::str_to_nsstring(extension);
        let file_path: ObjcId = msg_send![main_bundle, pathForResource:resource ofType:type_];
        if file_path.is_null() {
            on_loaded(Err(fs::Error::IOSAssetNoSuchFile));
            return;
        }
        let file_data: ObjcId = msg_send![class!(NSData), dataWithContentsOfFile: file_path];
        if file_data.is_null() {
            on_loaded(Err(fs::Error::IOSAssetNoData));
            return;
        }
        let bytes: *mut u8 = msg_send![file_data, bytes];
        if bytes.is_null() {
            on_loaded(Err(fs::Error::IOSAssetNoData));
            return;
        }
        let length: usize = msg_send![file_data, length];
        let slice = std::slice::from_raw_parts(bytes, length);
        on_loaded(Ok(slice.to_vec()))
    }
}

// this is the way to pass argument to UiApplicationMain
// this static will be used exactly once, to .take() the "run" arguments
#[allow(clippy::type_complexity)]
static mut RUN_ARGS: Option<(Box<dyn FnOnce() -> Box<dyn EventHandler>>, Conf)> = None;

pub unsafe fn run<F>(conf: Conf, f: F)
where
    F: 'static + FnOnce() -> Box<dyn EventHandler>,
{
    RUN_ARGS = Some((Box::new(f), conf));

    std::panic::set_hook(Box::new(|info| {
        let nsstring = apple_util::str_to_nsstring(&format!("{:?}", info));
        let _: () = frameworks::NSLog(nsstring);
    }));

    let argc = 1;
    let mut argv = b"Miniquad\0" as *const u8 as *mut i8;

    define_scene_delegate();
    let class: ObjcId = msg_send!(define_app_delegate(), class);
    let class_string = frameworks::NSStringFromClass(class as _);

    UIApplicationMain(argc, &mut argv, nil, class_string);
}
