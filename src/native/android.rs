use crate::{
    event::{EventHandler, KeyCode, KeyMods, TouchPhase},
    native::{
        egl::{self, LibEgl},
        NativeDisplayData,
    },
    window::{self, ImeEvent},
};

use std::{cell::RefCell, sync::mpsc, thread, time::Duration};

pub use crate::native::gl::{self, *};

mod keycodes;

pub use ndk_sys;

pub mod ndk_utils;

#[no_mangle]
pub unsafe extern "C" fn JNI_OnLoad(
    vm: *mut ndk_sys::JavaVM,
    _reserved: *mut std::ffi::c_void,
) -> ndk_sys::jint {
    VM = vm as *mut _ as _;

    ndk_sys::JNI_VERSION_1_6 as _
}

extern "C" {
    fn quad_main();
    fn SwappyGL_init(env: *mut ndk_sys::JNIEnv, activity: ndk_sys::jobject) -> bool;
    fn SwappyGL_isEnabled() -> bool;
    fn SwappyGL_destroy();
    fn SwappyGL_setWindow(window: *mut ndk_sys::ANativeWindow) -> bool;
    fn SwappyGL_swap(display: egl::EGLDisplay, surface: egl::EGLSurface) -> bool;
    fn SwappyGL_setSwapIntervalNS(swap_ns: u64);
    fn SwappyGL_setAutoSwapInterval(enabled: bool);
    fn SwappyGL_setAutoPipelineMode(enabled: bool);
    fn SwappyGL_resetFramePacing();
}

fn swap_interval_ns(fps: u16) -> u64 {
    let fps = u64::from(fps.max(1));
    (1_000_000_000 + fps - 1) / fps
}

/// Short recap on how miniquad on Android works
/// There is a MainActivity, a normal Java activity
/// It creates a View and pass a reference to a view to rust.
/// Rust spawn a thread that render things into this view as often as
/// possible.
/// Also MainActivty collects user input events and calls native rust functions.
///
/// This long explanation was to illustrate how we ended up with evets callback
/// and drawing in the different threads.
/// Message enum is used to send data from the callbacks to the drawing thread.
#[derive(Debug)]
enum Message {
    SurfaceChanged {
        width: i32,
        height: i32,
        buffer: (i32, i32),
    },
    SurfaceCreated {
        window: *mut ndk_sys::ANativeWindow,
    },
    SurfaceDestroyed,
    Touch {
        phase: TouchPhase,
        touch_id: u64,
        time: f64,
        x: f32,
        y: f32,
    },
    Character {
        character: u32,
    },
    ImePreedit {
        text: String,
        cursor: Option<usize>,
    },
    ImeCommit {
        text: String,
    },
    ImeEnd,
    KeyDown {
        keycode: KeyCode,
    },
    KeyUp {
        keycode: KeyCode,
    },
    Pause,
    Resume,
    Destroy,
    Request(crate::native::Request),
}
unsafe impl Send for Message {}

thread_local! {
    static MESSAGES_TX: RefCell<Option<mpsc::Sender<Message>>> = RefCell::new(None);
}

fn send_message(message: Message) {
    MESSAGES_TX.with(|tx| {
        let mut tx = tx.borrow_mut();
        tx.as_mut().unwrap().send(message).unwrap();
    })
}

unsafe fn jstring_to_string(env: *mut ndk_sys::JNIEnv, value: ndk_sys::jstring) -> String {
    if value.is_null() {
        return String::new();
    }
    let len = (**env).GetStringLength.unwrap()(env, value) as usize;
    let chars = (**env).GetStringChars.unwrap()(env, value, std::ptr::null_mut());
    if chars.is_null() {
        return String::new();
    }
    let text = String::from_utf16_lossy(std::slice::from_raw_parts(chars, len));
    (**env).ReleaseStringChars.unwrap()(env, value, chars);
    text
}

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

pub static mut ACTIVITY: ndk_sys::jobject = std::ptr::null_mut();
static mut VM: *mut ndk_sys::JavaVM = std::ptr::null_mut();

pub unsafe fn console_debug(msg: *const ::core::ffi::c_char) {
    ndk_sys::__android_log_write(
        ndk_sys::android_LogPriority_ANDROID_LOG_DEBUG as _,
        b"SAPP\0".as_ptr() as _,
        msg,
    );
}

pub unsafe fn console_info(msg: *const ::core::ffi::c_char) {
    ndk_sys::__android_log_write(
        ndk_sys::android_LogPriority_ANDROID_LOG_INFO as _,
        b"SAPP\0".as_ptr() as _,
        msg,
    );
}

pub unsafe fn console_warn(msg: *const ::core::ffi::c_char) {
    ndk_sys::__android_log_write(
        ndk_sys::android_LogPriority_ANDROID_LOG_WARN as _,
        b"SAPP\0".as_ptr() as _,
        msg,
    );
}

pub unsafe fn console_error(msg: *const ::core::ffi::c_char) {
    ndk_sys::__android_log_write(
        ndk_sys::android_LogPriority_ANDROID_LOG_ERROR as _,
        b"SAPP\0".as_ptr() as _,
        msg,
    );
}

// fn log_info(message: &str) {
//     use std::ffi::CString;

//     let msg = CString::new(message).unwrap_or_else(|_| panic!());

//     unsafe { console_info(msg.as_ptr()) };
// }

struct MainThreadState {
    libegl: LibEgl,
    egl_display: egl::EGLDisplay,
    egl_config: egl::EGLConfig,
    egl_context: egl::EGLContext,
    surface: egl::EGLSurface,
    window: *mut ndk_sys::ANativeWindow,
    event_handler: Box<dyn EventHandler>,
    quit: bool,
    fullscreen: bool,
    update_requested: bool,
    keymods: KeyMods,
    swappy_enabled: bool,
    swappy_initialized: bool,
    swappy_window_valid: bool,
    frame_pacing_applied: Option<crate::FramePacing>,
    swappy_swap_warning_logged: bool,
    paused: bool,
    pending_buffer_size: Option<(i32, i32)>,
}

impl MainThreadState {
    unsafe fn destroy_surface(&mut self) {
        self.pending_buffer_size = None;
        self.swappy_window_valid = false;
        self.frame_pacing_applied = None;
        if !self.surface.is_null() {
            (self.libegl.eglMakeCurrent)(
                self.egl_display,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            (self.libegl.eglDestroySurface)(self.egl_display, self.surface);
            self.surface = std::ptr::null_mut();
        }
        if !self.window.is_null() {
            ndk_sys::ANativeWindow_release(self.window);
            self.window = std::ptr::null_mut();
        }
    }

    unsafe fn update_surface(&mut self, window: *mut ndk_sys::ANativeWindow) {
        self.destroy_surface();
        self.window = window;

        self.surface = (self.libegl.eglCreateWindowSurface)(
            self.egl_display,
            self.egl_config,
            window as _,
            std::ptr::null_mut(),
        );

        if self.surface.is_null() {
            self.destroy_surface();
            panic!("Android EGL window surface creation failed");
        }

        let res = (self.libegl.eglMakeCurrent)(
            self.egl_display,
            self.surface,
            self.surface,
            self.egl_context,
        );

        if res == 0 {
            self.destroy_surface();
            panic!("Android EGL window surface activation failed");
        }

        self.reset_frame_pacing();
    }

    unsafe fn reset_frame_pacing(&mut self) {
        self.frame_pacing_applied = None;
        self.swappy_window_valid = false;
        if self.swappy_enabled && !self.window.is_null() {
            // Reset takes effect after swap. Rebind even a retained window so Swappy
            // then reapplies the requested interval instead of keeping its reset default.
            self.swappy_window_valid =
                SwappyGL_setWindow(std::ptr::null_mut()) && SwappyGL_setWindow(self.window);
            if self.swappy_window_valid {
                SwappyGL_resetFramePacing();
            }
        }
    }

    fn process_message(&mut self, msg: Message) {
        match msg {
            Message::SurfaceCreated { window } => unsafe {
                self.update_surface(window);
            },
            Message::SurfaceDestroyed => unsafe {
                self.destroy_surface();
            },
            Message::SurfaceChanged {
                width,
                height,
                buffer,
            } => {
                {
                    let mut d = crate::native_display().lock().unwrap();
                    d.screen_width = width as _;
                    d.screen_height = height as _;
                }
                self.pending_buffer_size = Some(buffer);
                self.update_requested = true;
                self.event_handler.resize_event(width as _, height as _);
            }
            Message::Touch {
                phase,
                touch_id,
                time,
                x,
                y,
            } => {
                {
                    let mut display = crate::native_display().lock().unwrap();
                    display
                        .pending_touch_events
                        .push(crate::window::TouchEvent {
                            phase,
                            id: touch_id,
                            time,
                            x,
                            y,
                        });
                    if phase == TouchPhase::Started {
                        display.touch_start_times.insert(touch_id, time);
                        display
                            .pending_touch_starts
                            .push(crate::window::TouchStart {
                                id: touch_id,
                                time,
                                x,
                                y,
                            });
                    }
                }
                self.event_handler.touch_event(phase, touch_id, x, y);
                if matches!(phase, TouchPhase::Ended | TouchPhase::Cancelled) {
                    crate::native_display()
                        .lock()
                        .unwrap()
                        .touch_start_times
                        .remove(&touch_id);
                }
            }
            Message::Character { character } => {
                if let Some(character) = char::from_u32(character) {
                    self.event_handler
                        .char_event(character, Default::default(), false);
                }
            }
            Message::ImePreedit { text, cursor } => {
                window::push_ime_event(ImeEvent::Preedit { text, cursor });
            }
            Message::ImeCommit { text } => {
                for character in text.chars() {
                    self.event_handler
                        .char_event(character, Default::default(), false);
                }
                window::push_ime_event(ImeEvent::End);
            }
            Message::ImeEnd => window::push_ime_event(ImeEvent::End),
            Message::KeyDown { keycode } => {
                match keycode {
                    KeyCode::LeftShift | KeyCode::RightShift => self.keymods.shift = true,
                    KeyCode::LeftControl | KeyCode::RightControl => self.keymods.ctrl = true,
                    KeyCode::LeftAlt | KeyCode::RightAlt => self.keymods.alt = true,
                    KeyCode::LeftSuper | KeyCode::RightSuper => self.keymods.logo = true,
                    _ => {}
                }
                self.event_handler
                    .key_down_event(keycode, self.keymods, false);
            }
            Message::KeyUp { keycode } => {
                match keycode {
                    KeyCode::LeftShift | KeyCode::RightShift => self.keymods.shift = false,
                    KeyCode::LeftControl | KeyCode::RightControl => self.keymods.ctrl = false,
                    KeyCode::LeftAlt | KeyCode::RightAlt => self.keymods.alt = false,
                    KeyCode::LeftSuper | KeyCode::RightSuper => self.keymods.logo = false,
                    _ => {}
                }
                self.event_handler.key_up_event(keycode, self.keymods);
            }
            Message::Pause => {
                self.paused = true;
                self.event_handler.window_minimized_event()
            }
            Message::Resume => {
                self.paused = false;
                self.keymods = KeyMods::default();
                {
                    let mut display = crate::native_display().lock().unwrap();
                    display.pending_touch_events.clear();
                    display.pending_touch_starts.clear();
                    display.touch_start_times.clear();
                }
                // The display may have changed refresh rate while no frames were submitted.
                unsafe { self.reset_frame_pacing() };
                if self.fullscreen {
                    unsafe {
                        let env = attach_jni_env();
                        set_full_screen(env, true);
                    }
                }

                self.event_handler.window_restored_event()
            }
            Message::Destroy => {
                self.quit = true;
                self.event_handler.quit_requested_event()
            }
            Message::Request(req) => self.process_request(req),
        }
    }

    fn frame(&mut self) {
        if self.surface.is_null() == false {
            if let Some(expected) = self.pending_buffer_size {
                // EGL may keep the previous back buffer until the next swap.
                let mut w = 0;
                let mut h = 0;
                let measured = unsafe {
                    (self.libegl.eglQuerySurface)(
                        self.egl_display,
                        self.surface,
                        egl::EGL_WIDTH as i32,
                        &mut w,
                    ) != 0
                        && (self.libegl.eglQuerySurface)(
                            self.egl_display,
                            self.surface,
                            egl::EGL_HEIGHT as i32,
                            &mut h,
                        ) != 0
                };
                let size = if measured && w > 0 && h > 0 {
                    (w, h)
                } else {
                    expected
                };
                let mut d = crate::native_display().lock().unwrap();
                d.drawable_size = (size != (d.screen_width, d.screen_height)).then_some(size);
                if size == expected {
                    self.pending_buffer_size = None;
                }
            }
        }
        self.event_handler.update();
        if !self.surface.is_null() {
            self.update_requested = false;
            self.event_handler.draw();

            let requested = crate::frame_pacing::requested();
            if self.frame_pacing_applied != Some(requested) {
                match requested {
                    crate::FramePacing::Target(fps)
                        if self.swappy_enabled && self.swappy_window_valid =>
                    unsafe {
                        (self.libegl.eglSwapInterval)(self.egl_display, 1);
                        SwappyGL_setSwapIntervalNS(swap_interval_ns(fps));
                    },
                    crate::FramePacing::Unlimited => unsafe {
                        (self.libegl.eglSwapInterval)(self.egl_display, 0);
                    },
                    crate::FramePacing::Target(_) => unsafe {
                        // ponytail: native refresh fallback only; never restore the unstable timer.
                        (self.libegl.eglSwapInterval)(self.egl_display, 1);
                    },
                }
                self.frame_pacing_applied = Some(requested);
            }

            let swapped = match requested {
                crate::FramePacing::Target(_)
                    if self.swappy_enabled && self.swappy_window_valid =>
                unsafe { SwappyGL_swap(self.egl_display, self.surface) },
                _ => unsafe { (self.libegl.eglSwapBuffers)(self.egl_display, self.surface) != 0 },
            };
            if !swapped
                && self.swappy_enabled
                && self.swappy_window_valid
                && matches!(requested, crate::FramePacing::Target(_))
                && !self.swappy_swap_warning_logged
            {
                unsafe {
                    console_warn(b"SwappyGL_swap failed; frame was not presented\0".as_ptr()
                        as *const std::ffi::c_char);
                }
                self.swappy_swap_warning_logged = true;
            }
        }
        let mut display = crate::native_display().lock().unwrap();
        display.pending_touch_starts.clear();
        display.pending_touch_events.clear();
    }

    fn process_request(&mut self, request: crate::native::Request) {
        use crate::native::Request::*;

        match request {
            ScheduleUpdate => {
                self.update_requested = true;
            }
            SetFullscreen(fullscreen) => {
                unsafe {
                    let env = attach_jni_env();
                    set_full_screen(env, fullscreen);
                }
                self.fullscreen = fullscreen;
            }
            ShowKeyboard(show) => unsafe {
                let env = attach_jni_env();
                ndk_utils::call_void_method!(env, ACTIVITY, "showKeyboard", "(Z)V", show as i32);
            },
            SetImePosition { .. } => {
                // IME position control not applicable on Android
            }
            SetImeEnabled(enabled) => unsafe {
                let env = attach_jni_env();
                ndk_utils::call_void_method!(
                    env,
                    ACTIVITY,
                    "setImeEnabled",
                    "(Z)V",
                    enabled as i32
                );
                if !enabled {
                    window::push_ime_event(ImeEvent::End);
                }
            },
            _ => {}
        }
    }
}

/// Get the JNI Env by calling ndk's AttachCurrentThread
///
/// Safety note: This function is not exactly correct now, it should be fixed!
///
/// AttachCurrentThread should be called at least once for any given thread that
/// wants to use the JNI and DetachCurrentThread should be called only once, when
/// the thread stack is empty and the thread is about to stop
///
/// calling AttachCurrentThread from the same thread multiple time is very cheap
///
/// BUT! there is no DetachCurrentThread call right now, this code:
/// `thread::spawn(|| attach_jni_env());` will lead to internal jni crash :/
/// thread::spawn(|| { attach_jni_env(); loop {} }); is basically what miniquad
/// is doing. this is not correct, but works
/// TODO: the problem here -
/// TODO:   thread::spawn(|| { Attach(); .. Detach() }); will not work as well.
/// TODO: JNI will check that thread's stack is still alive and will crash.
///
/// TODO: Figure how to get into the thread destructor to correctly call Detach
/// TODO: (this should be a GH issue)
/// TODO: for reference - grep for "pthread_setspecific" in SDL2 sources, SDL fixed it!
pub unsafe fn attach_jni_env() -> *mut ndk_sys::JNIEnv {
    let mut env: *mut ndk_sys::JNIEnv = std::ptr::null_mut();
    let attach_current_thread = (**VM).AttachCurrentThread.unwrap();

    let res = attach_current_thread(VM, &mut env, std::ptr::null_mut());
    assert!(res == 0);

    env
}

pub struct AndroidClipboard {}
impl AndroidClipboard {
    pub fn new() -> AndroidClipboard {
        AndroidClipboard {}
    }
}
impl crate::native::Clipboard for AndroidClipboard {
    fn get(&mut self) -> Option<String> {
        unsafe {
            let env = attach_jni_env();

            let text = ndk_utils::call_object_method!(
                env,
                ACTIVITY,
                "getClipboardText",
                "()Ljava/lang/String;"
            );
            if text.is_null() {
                return None;
            }

            let text = ndk_utils::get_utf_str!(env, text);
            Some(text)
        }
    }

    fn set(&mut self, data: &str) {
        let data = std::ffi::CString::new(data).unwrap();
        unsafe {
            let env = attach_jni_env();

            let new_string_utf = (**env).NewStringUTF.unwrap();
            let jtext = new_string_utf(env, data.as_ptr());

            ndk_utils::call_void_method!(
                env,
                ACTIVITY,
                "setClipboardText",
                "(Ljava/lang/String;)V",
                jtext
            );
        }
    }
}

pub unsafe fn run<F>(conf: crate::conf::Conf, f: F)
where
    F: 'static + FnOnce() -> Box<dyn EventHandler>,
{
    if conf.platform.android_panic_hook {
        use std::ffi::CString;
        use std::panic;

        panic::set_hook(Box::new(|info| {
            let msg = CString::new(format!("{info}")).unwrap_or_else(|_| {
                CString::new(format!("MALFORMED ERROR MESSAGE {:?}", info.location())).unwrap()
            });
            console_error(msg.as_ptr());
        }));
    }

    if conf.fullscreen {
        let env = attach_jni_env();
        set_full_screen(env, true);
    }

    // yeah, just adding Send to outer F will do it, but it will brake the API
    // in other backends
    struct SendHack<F>(F);
    unsafe impl<F> Send for SendHack<F> {}

    let f = SendHack(f);

    let (tx, rx) = mpsc::channel();

    let tx2 = tx.clone();
    MESSAGES_TX.with(move |messages_tx| *messages_tx.borrow_mut() = Some(tx2));

    thread::spawn(move || {
        let mut libegl = LibEgl::try_load().expect("Cant load LibEGL");

        // Retain exactly the latest acquired native window until Android has
        // also reported its size. A surface may be replaced or destroyed while
        // startup is still waiting for SurfaceChanged.
        //
        // sometimes before launching an app android will show a permission dialog
        // it is important to create GL context only after a first SurfaceChanged
        let mut window: *mut ndk_sys::ANativeWindow = std::ptr::null_mut();
        let (screen_width, screen_height, buffer_size) = loop {
            match rx.recv() {
                Ok(Message::SurfaceCreated {
                    window: next_window,
                }) => {
                    if !window.is_null() {
                        ndk_sys::ANativeWindow_release(window);
                    }
                    window = next_window;
                }
                Ok(Message::SurfaceDestroyed) => {
                    if !window.is_null() {
                        ndk_sys::ANativeWindow_release(window);
                        window = std::ptr::null_mut();
                    }
                }
                Ok(Message::SurfaceChanged {
                    width,
                    height,
                    buffer,
                }) if !window.is_null() => {
                    break (width, height, buffer);
                }
                Ok(Message::Destroy) => {
                    if !window.is_null() {
                        ndk_sys::ANativeWindow_release(window);
                    }
                    return;
                }
                Ok(_) => {}
                Err(_) => {
                    if !window.is_null() {
                        ndk_sys::ANativeWindow_release(window);
                    }
                    panic!("Android native message channel disconnected");
                }
            }
        };

        let (egl_context, egl_config, egl_display) = match crate::native::egl::create_egl_context(
            &mut libegl,
            std::ptr::null_mut(), /* EGL_DEFAULT_DISPLAY */
            conf.platform.framebuffer_alpha,
            conf.sample_count,
        ) {
            Ok(context) => context,
            Err(error) => {
                ndk_sys::ANativeWindow_release(window);
                panic!("Cant create EGL context: {}", error);
            }
        };

        assert!(!egl_display.is_null());
        assert!(!egl_config.is_null());

        crate::native::gl::load_gl_funcs(|proc| {
            let name = std::ffi::CString::new(proc).unwrap();
            (libegl.eglGetProcAddress)(name.as_ptr() as _)
        });

        let surface = (libegl.eglCreateWindowSurface)(
            egl_display,
            egl_config,
            window as _,
            std::ptr::null_mut(),
        );

        if surface.is_null() {
            ndk_sys::ANativeWindow_release(window);
            (libegl.eglDestroyContext)(egl_display, egl_context);
            (libegl.eglTerminate)(egl_display);
            panic!("Android EGL window surface creation failed");
        }

        if (libegl.eglMakeCurrent)(egl_display, surface, surface, egl_context) == 0 {
            (libegl.eglDestroySurface)(egl_display, surface);
            ndk_sys::ANativeWindow_release(window);
            (libegl.eglDestroyContext)(egl_display, egl_context);
            (libegl.eglTerminate)(egl_display);
            panic!("Android EGL window surface activation failed");
        }

        let env = attach_jni_env();
        let swappy_initialized = SwappyGL_init(env, ACTIVITY);
        let swappy_enabled = swappy_initialized && SwappyGL_isEnabled();
        if swappy_enabled {
            SwappyGL_setAutoSwapInterval(false);
            SwappyGL_setAutoPipelineMode(false);
        } else if swappy_initialized {
            console_warn(
                b"SwappyGL initialized but is not enabled; using EGL frame pacing\0".as_ptr()
                    as *const std::ffi::c_char,
            );
        } else {
            console_warn(
                b"SwappyGL initialization failed; using EGL frame pacing\0".as_ptr()
                    as *const std::ffi::c_char,
            );
        }
        let swappy_window_valid = swappy_enabled && SwappyGL_setWindow(window);

        let clipboard = Box::new(AndroidClipboard::new());
        let tx_fn = Box::new(move |req| tx.send(Message::Request(req)).unwrap());
        crate::set_or_replace_display(NativeDisplayData {
            high_dpi: conf.high_dpi,
            drawable_size: (buffer_size != (screen_width, screen_height)).then_some(buffer_size),
            blocking_event_loop: conf.platform.blocking_event_loop,
            ..NativeDisplayData::new(screen_width as _, screen_height as _, tx_fn, clipboard)
        });

        let event_handler = f.0();
        let mut s = MainThreadState {
            libegl,
            egl_display,
            egl_config,
            egl_context,
            surface,
            window,
            event_handler,
            quit: false,
            fullscreen: conf.fullscreen,
            update_requested: true,
            keymods: KeyMods {
                shift: false,
                ctrl: false,
                alt: false,
                logo: false,
            },
            swappy_enabled,
            swappy_initialized,
            swappy_window_valid,
            frame_pacing_applied: None,
            swappy_swap_warning_logged: false,
            paused: false,
            pending_buffer_size: Some(buffer_size),
        };

        let rx_timeout = conf
            .platform
            .sleep_interval_ms
            .map(|sleep| Duration::from_millis(sleep as u64));

        while !s.quit {
            if s.paused || s.surface.is_null() {
                match rx.recv() {
                    Ok(message) => s.process_message(message),
                    Err(_) => panic!("Android native message channel disconnected"),
                }
                continue;
            }

            let block_on_wait = conf.platform.blocking_event_loop && !s.update_requested;

            if block_on_wait {
                // We don't need to loop here because the loop above consumes all
                // available messages. Instead we are going to block until receiving here.

                match rx_recv(&rx, rx_timeout) {
                    Ok(msg) => s.process_message(msg),
                    // Timeout so time to do periodic update()
                    Err(mpsc::RecvTimeoutError::Timeout) => s.update_requested = true,
                    Err(mpsc::RecvTimeoutError::Disconnected) => panic!(),
                }
            } else {
                // process all the messages from the main thread
                while let Ok(msg) = rx.try_recv() {
                    s.process_message(msg);
                }
            }

            if s.paused || s.surface.is_null() {
                continue;
            }

            if !conf.platform.blocking_event_loop || s.update_requested {
                s.frame();
            }

            thread::yield_now();
        }

        if s.swappy_initialized {
            SwappyGL_destroy();
            s.swappy_initialized = false;
        }
        s.destroy_surface();
        (s.libegl.eglDestroyContext)(s.egl_display, s.egl_context);
        (s.libegl.eglTerminate)(s.egl_display);
    });
}

/// Adds a call to Receiver as if there was a `.recv_timeout_opt(timeout)`
/// where the `timeout` arg is optional.
fn rx_recv<T>(
    rx: &mpsc::Receiver<T>,
    timeout: Option<Duration>,
) -> Result<T, mpsc::RecvTimeoutError> {
    match timeout {
        Some(timeout) => rx.recv_timeout(timeout),
        // No timeout specified so just do a normal blocking recv()
        None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
    }
}

#[no_mangle]
extern "C" fn jni_on_load(vm: *mut std::ffi::c_void) {
    unsafe {
        VM = vm as _;
    }
}

unsafe fn create_native_window(surface: ndk_sys::jobject) -> *mut ndk_sys::ANativeWindow {
    let env = attach_jni_env();

    ndk_sys::ANativeWindow_fromSurface(env, surface)
}

#[no_mangle]
pub unsafe extern "C" fn Java_quad_1native_QuadNative_activityOnCreate(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
    activity: ndk_sys::jobject,
) {
    let env = attach_jni_env();
    ACTIVITY = (**env).NewGlobalRef.unwrap()(env, activity);
    quad_main();
}

#[no_mangle]
unsafe extern "C" fn Java_quad_1native_QuadNative_activityOnResume(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
) {
    send_message(Message::Resume);
}

#[no_mangle]
unsafe extern "C" fn Java_quad_1native_QuadNative_activityOnPause(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
) {
    send_message(Message::Pause);
}

#[no_mangle]
unsafe extern "C" fn Java_quad_1native_QuadNative_activityOnDestroy(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
) {
    send_message(Message::Destroy);
}

#[no_mangle]
extern "C" fn Java_quad_1native_QuadNative_surfaceOnSurfaceCreated(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
    surface: ndk_sys::jobject,
) {
    let window = unsafe { create_native_window(surface) };
    send_message(Message::SurfaceCreated { window });
}

#[no_mangle]
extern "C" fn Java_quad_1native_QuadNative_surfaceOnSurfaceDestroyed(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
    _surface: ndk_sys::jobject,
) {
    send_message(Message::SurfaceDestroyed);
}

#[no_mangle]
extern "C" fn Java_quad_1native_QuadNative_surfaceOnSurfaceChanged(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
    _: ndk_sys::jobject,
    width: ndk_sys::jint,
    height: ndk_sys::jint,
) {
    send_message(Message::SurfaceChanged {
        width: width as _,
        height: height as _,
        buffer: (width, height),
    });
}

#[no_mangle]
extern "C" fn Java_quad_1native_QuadNative_surfaceOnSurfaceSized(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
    width: ndk_sys::jint,
    height: ndk_sys::jint,
    buffer_width: ndk_sys::jint,
    buffer_height: ndk_sys::jint,
) {
    if width > 0 && height > 0 && buffer_width > 0 && buffer_height > 0 {
        send_message(Message::SurfaceChanged {
            width,
            height,
            buffer: (buffer_width, buffer_height),
        });
    }
}

pub(crate) fn set_render_scale(scale: f32) -> bool {
    // Custom activities built against the older Java template may omit this optional bridge.
    unsafe {
        let env = attach_jni_env();
        let jni = &**env;
        let class = jni.GetObjectClass.unwrap()(env, ACTIVITY);
        if class.is_null() {
            jni.ExceptionClear.unwrap()(env);
            return false;
        }
        let method = jni.GetMethodID.unwrap()(
            env,
            class,
            b"setRenderScale\0".as_ptr().cast(),
            b"(F)V\0".as_ptr().cast(),
        );
        jni.DeleteLocalRef.unwrap()(env, class);
        if method.is_null() {
            jni.ExceptionClear.unwrap()(env);
            return false;
        }
        jni.CallVoidMethodA.unwrap()(env, ACTIVITY, method, &ndk_sys::jvalue { f: scale });
        if jni.ExceptionCheck.unwrap()(env) != 0 {
            jni.ExceptionClear.unwrap()(env);
            return false;
        }
        true
    }
}

#[no_mangle]
extern "C" fn Java_quad_1native_QuadNative_surfaceOnTouch(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
    touch_id: ndk_sys::jint,
    action: ndk_sys::jint,
    time: ndk_sys::jdouble,
    x: ndk_sys::jfloat,
    y: ndk_sys::jfloat,
) {
    let phase = match action {
        0 => TouchPhase::Moved,
        1 => TouchPhase::Ended,
        2 => TouchPhase::Started,
        3 => TouchPhase::Cancelled,
        x => panic!("Unsupported touch phase: {}", x),
    };

    send_message(Message::Touch {
        phase,
        touch_id: touch_id as _,
        time: time as _,
        x: x as f32,
        y: y as f32,
    });
}

#[no_mangle]
extern "C" fn Java_quad_1native_QuadNative_surfaceOnKeyDown(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
    keycode: ndk_sys::jint,
) {
    let keycode = keycodes::translate_keycode(keycode as _);

    send_message(Message::KeyDown { keycode });
}

#[no_mangle]
extern "C" fn Java_quad_1native_QuadNative_surfaceOnKeyUp(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
    keycode: ndk_sys::jint,
) {
    let keycode = keycodes::translate_keycode(keycode as _);

    send_message(Message::KeyUp { keycode });
}

#[no_mangle]
extern "C" fn Java_quad_1native_QuadNative_surfaceOnCharacter(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
    character: ndk_sys::jint,
) {
    send_message(Message::Character {
        character: character as u32,
    });
}

#[no_mangle]
unsafe extern "C" fn Java_quad_1native_QuadNative_surfaceOnImePreedit(
    env: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
    text: ndk_sys::jstring,
    cursor: ndk_sys::jint,
) {
    let text = jstring_to_string(env, text);
    let cursor = (cursor >= 0).then(|| utf16_cursor_to_utf8(&text, cursor as usize));
    send_message(Message::ImePreedit { text, cursor });
}

#[no_mangle]
unsafe extern "C" fn Java_quad_1native_QuadNative_surfaceOnImeCommit(
    env: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
    text: ndk_sys::jstring,
) {
    send_message(Message::ImeCommit {
        text: jstring_to_string(env, text),
    });
}

#[no_mangle]
extern "C" fn Java_quad_1native_QuadNative_surfaceOnImeEnd(
    _: *mut ndk_sys::JNIEnv,
    _: ndk_sys::jobject,
) {
    send_message(Message::ImeEnd);
}

unsafe fn set_full_screen(env: *mut ndk_sys::JNIEnv, fullscreen: bool) {
    ndk_utils::call_void_method!(env, ACTIVITY, "setFullScreen", "(Z)V", fullscreen as i32);
}

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct android_asset {
    pub content: *mut ::core::ffi::c_char,
    pub content_length: ::core::ffi::c_int,
}

// According to documentation, AAssetManager_fromJava is as available as an
// AAssetManager_open, which was used before
// For some reason it is missing fron ndk_sys binding
extern "C" {
    pub fn AAssetManager_fromJava(
        env: *mut ndk_sys::JNIEnv,
        assetManager: ndk_sys::jobject,
    ) -> *mut ndk_sys::AAssetManager;
}

pub(crate) unsafe fn load_asset(filepath: &std::ffi::CStr) -> Option<Vec<u8>> {
    let env = attach_jni_env();
    let jni = &**env;
    if ACTIVITY.is_null() || jni.ExceptionCheck.unwrap()(env) != 0 {
        return None;
    }
    let class = jni.GetObjectClass.unwrap()(env, ACTIVITY);
    if class.is_null() {
        jni.ExceptionClear.unwrap()(env);
        return None;
    }
    let mid = jni.GetMethodID.unwrap()(
        env,
        class,
        b"getAssets\0".as_ptr() as _,
        b"()Landroid/content/res/AssetManager;\0".as_ptr() as _,
    );
    jni.DeleteLocalRef.unwrap()(env, class);
    if mid.is_null() {
        jni.ExceptionClear.unwrap()(env);
        return None;
    }
    let asset_manager = jni.CallObjectMethod.unwrap()(env, ACTIVITY, mid);
    if jni.ExceptionCheck.unwrap()(env) != 0 || asset_manager.is_null() {
        jni.ExceptionClear.unwrap()(env);
        return None;
    }
    // The native manager borrows the Java object. Keep the local reference
    // alive through AAsset_close, including on allocation and read failures.
    let mgr = AAssetManager_fromJava(env, asset_manager);
    let result = if mgr.is_null() || jni.ExceptionCheck.unwrap()(env) != 0 {
        jni.ExceptionClear.unwrap()(env);
        None
    } else {
        let asset = ndk_sys::AAssetManager_open(
            mgr,
            filepath.as_ptr(),
            ndk_sys::AASSET_MODE_STREAMING as _,
        );
        if asset.is_null() {
            None
        } else {
            let bytes = read_asset(asset);
            ndk_sys::AAsset_close(asset);
            bytes
        }
    };
    jni.DeleteLocalRef.unwrap()(env, asset_manager);
    result
}

unsafe fn read_asset(asset: *mut ndk_sys::AAsset) -> Option<Vec<u8>> {
    use std::convert::TryFrom;

    let length = usize::try_from(ndk_sys::AAsset_getLength64(asset)).ok()?;
    let mut bytes = Vec::<u8>::new();
    bytes.try_reserve_exact(length).ok()?;
    while bytes.len() < length {
        // AAsset_read returns an int and can complete only part of the request.
        let count = (length - bytes.len()).min(i32::MAX as usize);
        let read = ndk_sys::AAsset_read(
            asset,
            bytes.spare_capacity_mut().as_mut_ptr().cast(),
            count as _,
        );
        if read <= 0 || read as usize > count {
            return None;
        }
        // SAFETY: at least count bytes were reserved above. Only the prefix
        // just initialized by the NDK is exposed to the caller.
        bytes.set_len(bytes.len() + read as usize);
    }
    Some(bytes)
}
