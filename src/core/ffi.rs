//! Raw libmpv bindings, resolved at runtime.
//!
//! Transcribed from `include/mpv/client.h` of `mpv-dev-x86_64-20261204-git-97f1d50712`,
//! client API version 2.7.
//!
//! C enums are kept as plain integers, because a DLL may return values this header doesn't list.

use std::ffi::{c_char, c_int, c_ulong, c_void};
use std::path::Path;

use libloading::os::windows::{
    LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, Library,
};

/// `MPV_CLIENT_API_VERSION` of the header above.
pub const MPV_MAJOR_VERSION: u32 = 2;
pub const MPV_MINOR_VERSION: u32 = 7;

pub type MpvFormat = c_int;
pub const MPV_FORMAT_NONE: MpvFormat = 0;
pub const MPV_FORMAT_STRING: MpvFormat = 1;
pub const MPV_FORMAT_FLAG: MpvFormat = 3;
pub const MPV_FORMAT_INT64: MpvFormat = 4;
pub const MPV_FORMAT_DOUBLE: MpvFormat = 5;
pub const MPV_FORMAT_NODE: MpvFormat = 6;
pub const MPV_FORMAT_NODE_ARRAY: MpvFormat = 7;
pub const MPV_FORMAT_NODE_MAP: MpvFormat = 8;
pub const MPV_FORMAT_BYTE_ARRAY: MpvFormat = 9;

pub type MpvEventId = c_int;
pub const MPV_EVENT_NONE: MpvEventId = 0;
pub const MPV_EVENT_SHUTDOWN: MpvEventId = 1;
pub const MPV_EVENT_LOG_MESSAGE: MpvEventId = 2;
pub const MPV_EVENT_COMMAND_REPLY: MpvEventId = 5;
pub const MPV_EVENT_END_FILE: MpvEventId = 7;
pub const MPV_EVENT_FILE_LOADED: MpvEventId = 8;
pub const MPV_EVENT_VIDEO_RECONFIG: MpvEventId = 17;
pub const MPV_EVENT_AUDIO_RECONFIG: MpvEventId = 18;
pub const MPV_EVENT_PLAYBACK_RESTART: MpvEventId = 21;
pub const MPV_EVENT_PROPERTY_CHANGE: MpvEventId = 22;
pub const MPV_EVENT_QUEUE_OVERFLOW: MpvEventId = 24;

pub const MPV_ERROR_PROPERTY_UNAVAILABLE: c_int = -10;

pub const MPV_END_FILE_REASON_EOF: c_int = 0;
pub const MPV_END_FILE_REASON_ERROR: c_int = 4;

pub const MPV_LOG_LEVEL_ERROR: c_int = 20;
pub const MPV_LOG_LEVEL_WARN: c_int = 30;

/// Opaque `mpv_handle`.
#[repr(C)]
pub struct MpvHandle {
    _opaque: [u8; 0],
}

#[repr(C)]
pub struct MpvEvent {
    pub event_id: MpvEventId,
    pub error: c_int,
    pub reply_userdata: u64,
    pub data: *mut c_void,
}

#[repr(C)]
pub struct MpvEventProperty {
    pub name: *const c_char,
    pub format: MpvFormat,
    pub data: *mut c_void,
}

#[repr(C)]
pub struct MpvEventLogMessage {
    pub prefix: *const c_char,
    pub level: *const c_char,
    pub text: *const c_char,
    pub log_level: c_int,
}

#[repr(C)]
pub struct MpvEventEndFile {
    pub reason: c_int,
    pub error: c_int,
    pub playlist_entry_id: i64,
    pub playlist_insert_id: i64,
    pub playlist_insert_num_entries: c_int,
}

/// `mpv_node`: a value of the type `format` names.
#[repr(C)]
pub struct MpvNode {
    pub u: MpvNodeValue,
    pub format: MpvFormat,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union MpvNodeValue {
    pub string: *mut c_char,
    pub flag: c_int,
    pub int64: i64,
    pub double: f64,
    pub list: *mut MpvNodeList,
    pub ba: *mut MpvByteArray,
}

impl MpvNode {
    pub fn empty() -> Self {
        Self {
            u: MpvNodeValue { int64: 0 },
            format: MPV_FORMAT_NONE,
        }
    }
}

/// `mpv_node_list`. For a map, `keys` has `num` entries too.
#[repr(C)]
pub struct MpvNodeList {
    pub num: c_int,
    pub values: *mut MpvNode,
    pub keys: *mut *mut c_char,
}

#[repr(C)]
pub struct MpvByteArray {
    pub data: *mut c_void,
    pub size: usize,
}

macro_rules! mpv_api {
    ($($field:ident = $symbol:literal: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        /// libmpv entry points. Holds an `Arc<Library>` so the DLL stays loaded for as long as
        /// any `MpvApi` clone exists.
        #[derive(Clone)]
        pub struct MpvApi {
            _library: std::sync::Arc<Library>,
            $(pub $field: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
        }

        impl MpvApi {
            pub fn resolve(library: std::sync::Arc<Library>) -> Result<Self, libloading::Error> {
                Ok(Self {
                    $($field: {
                        // SAFETY: the signature is transcribed from the client.h named in the
                        // module docs, and `Self` retains `Arc<Library>` so pointers stay valid.
                        unsafe {
                            *library.get::<unsafe extern "C" fn($($arg),*) $(-> $ret)?>(
                                $symbol.to_bytes_with_nul(),
                            )?
                        }
                    },)*
                    _library: library,
                })
            }
        }
    };
}

mpv_api! {
    client_api_version = c"mpv_client_api_version": fn() -> c_ulong;
    error_string = c"mpv_error_string": fn(c_int) -> *const c_char;
    free = c"mpv_free": fn(*mut c_void);
    create = c"mpv_create": fn() -> *mut MpvHandle;
    initialize = c"mpv_initialize": fn(*mut MpvHandle) -> c_int;
    terminate_destroy = c"mpv_terminate_destroy": fn(*mut MpvHandle);
    set_option = c"mpv_set_option":
        fn(*mut MpvHandle, *const c_char, MpvFormat, *mut c_void) -> c_int;
    set_option_string = c"mpv_set_option_string":
        fn(*mut MpvHandle, *const c_char, *const c_char) -> c_int;
    command = c"mpv_command": fn(*mut MpvHandle, *mut *const c_char) -> c_int;
    command_async = c"mpv_command_async": fn(*mut MpvHandle, u64, *mut *const c_char) -> c_int;
    command_ret = c"mpv_command_ret":
        fn(*mut MpvHandle, *mut *const c_char, *mut MpvNode) -> c_int;
    free_node_contents = c"mpv_free_node_contents": fn(*mut MpvNode);
    set_property_async = c"mpv_set_property_async":
        fn(*mut MpvHandle, u64, *const c_char, MpvFormat, *mut c_void) -> c_int;
    get_property = c"mpv_get_property":
        fn(*mut MpvHandle, *const c_char, MpvFormat, *mut c_void) -> c_int;
    observe_property = c"mpv_observe_property":
        fn(*mut MpvHandle, u64, *const c_char, MpvFormat) -> c_int;
    request_log_messages = c"mpv_request_log_messages":
        fn(*mut MpvHandle, *const c_char) -> c_int;
    wait_event = c"mpv_wait_event": fn(*mut MpvHandle, f64) -> *mut MpvEvent;
    wakeup = c"mpv_wakeup": fn(*mut MpvHandle);
}

/// Loads `libmpv-2.dll` from exactly `path`, never through the default DLL search order.
pub fn load_library(path: &Path) -> Result<Library, libloading::Error> {
    // SAFETY: loading runs the DLL's initialisers. This is the libmpv build shipped next to the
    // executable, which has no preconditions for being loaded.
    unsafe {
        Library::load_with_flags(
            path,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        )
    }
}

const LC_NUMERIC: c_int = 4;

unsafe extern "C" {
    /// From the Universal CRT, which libmpv-2.dll shares with this executable.
    fn setlocale(category: c_int, locale: *const c_char) -> *mut c_char;
}

/// `mpv_create` refuses to run unless `LC_NUMERIC` is `"C"`.
pub fn set_c_numeric_locale() -> bool {
    // SAFETY: both arguments are valid, and the returned pointer is only compared to null.
    unsafe { !setlocale(LC_NUMERIC, c"C".as_ptr()).is_null() }
}
