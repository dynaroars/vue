use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::ptr;

pub type Keysym = u32;
pub type Keycode = u32;
pub type ModIndex = u32;

pub const KEY_NO_SYMBOL: Keysym = 0x0000;
pub const MOD_INVALID: ModIndex = 0xffff_ffff;

pub const MOD_SHIFT: u8 = 1 << 0;
pub const MOD_CTRL: u8 = 1 << 1;
pub const MOD_ALT: u8 = 1 << 2;

// Common XKB keysyms needed for terminal input encoding.
pub mod keys {
    use super::Keysym;
    pub const BACKSPACE: Keysym = 0xff08;
    pub const TAB: Keysym = 0xff09;
    pub const RETURN: Keysym = 0xff0d;
    pub const ESCAPE: Keysym = 0xff1b;
    pub const DELETE: Keysym = 0xffff;
    pub const ISO_LEFT_TAB: Keysym = 0xfe20;

    pub const HOME: Keysym = 0xff50;
    pub const LEFT: Keysym = 0xff51;
    pub const UP: Keysym = 0xff52;
    pub const RIGHT: Keysym = 0xff53;
    pub const DOWN: Keysym = 0xff54;
    pub const PAGE_UP: Keysym = 0xff55;
    pub const PAGE_DOWN: Keysym = 0xff56;
    pub const END: Keysym = 0xff57;
    pub const INSERT: Keysym = 0xff63;

    pub const F1: Keysym = 0xffbe;
    pub const F2: Keysym = 0xffbf;
    pub const F3: Keysym = 0xffc0;
    pub const F4: Keysym = 0xffc1;
    pub const F5: Keysym = 0xffc2;
    pub const F6: Keysym = 0xffc3;
    pub const F7: Keysym = 0xffc4;
    pub const F8: Keysym = 0xffc5;
    pub const F9: Keysym = 0xffc6;
    pub const F10: Keysym = 0xffc7;
    pub const F11: Keysym = 0xffc8;
    pub const F12: Keysym = 0xffc9;

    pub const KP_ENTER: Keysym = 0xff8d;
    pub const KP_HOME: Keysym = 0xff95;
    pub const KP_LEFT: Keysym = 0xff96;
    pub const KP_UP: Keysym = 0xff97;
    pub const KP_RIGHT: Keysym = 0xff98;
    pub const KP_DOWN: Keysym = 0xff99;
    pub const KP_PAGE_UP: Keysym = 0xff9a;
    pub const KP_PAGE_DOWN: Keysym = 0xff9b;
    pub const KP_END: Keysym = 0xff9c;
    pub const KP_INSERT: Keysym = 0xff9e;
    pub const KP_DELETE: Keysym = 0xff9f;
}

const XKB_KEYMAP_FORMAT_TEXT_V1: c_uint = 1;
const XKB_STATE_MODS_EFFECTIVE: c_uint = 1 << 3;
const XKB_COMPOSE_FEED_ACCEPTED: c_int = 1;
const XKB_COMPOSE_NOTHING: c_int = 0;
const XKB_COMPOSE_COMPOSING: c_int = 1;
const XKB_COMPOSE_COMPOSED: c_int = 2;
const XKB_COMPOSE_CANCELLED: c_int = 3;

#[link(name = "xkbcommon")]
unsafe extern "C" {
    fn xkb_context_new(flags: c_uint) -> *mut c_void;
    fn xkb_context_unref(ctx: *mut c_void);

    fn xkb_keymap_new_from_string(
        ctx: *mut c_void,
        string: *const c_char,
        format: c_uint,
        flags: c_uint,
    ) -> *mut c_void;
    fn xkb_keymap_unref(keymap: *mut c_void);
    fn xkb_keymap_mod_get_index(keymap: *mut c_void, name: *const c_char) -> ModIndex;
    fn xkb_keymap_key_repeats(keymap: *mut c_void, key: Keycode) -> c_int;

    fn xkb_state_new(keymap: *mut c_void) -> *mut c_void;
    fn xkb_state_unref(state: *mut c_void);
    fn xkb_state_update_mask(
        state: *mut c_void,
        depressed_mods: u32,
        latched_mods: u32,
        locked_mods: u32,
        depressed_layout: u32,
        latched_layout: u32,
        locked_layout: u32,
    ) -> c_uint;
    fn xkb_state_key_get_one_sym(state: *mut c_void, key: Keycode) -> Keysym;
    fn xkb_state_mod_index_is_active(
        state: *mut c_void,
        idx: ModIndex,
        comp: c_uint,
    ) -> c_int;

    fn xkb_keysym_to_utf32(sym: Keysym) -> u32;
    fn xkb_keysym_to_lower(sym: Keysym) -> Keysym;
    fn xkb_keysym_from_name(name: *const c_char, flags: c_uint) -> Keysym;

    fn xkb_compose_table_new_from_locale(
        ctx: *mut c_void,
        locale: *const c_char,
        flags: c_uint,
    ) -> *mut c_void;
    fn xkb_compose_table_unref(table: *mut c_void);

    fn xkb_compose_state_new(table: *mut c_void, flags: c_uint) -> *mut c_void;
    fn xkb_compose_state_unref(state: *mut c_void);
    fn xkb_compose_state_feed(state: *mut c_void, sym: Keysym) -> c_int;
    fn xkb_compose_state_get_status(state: *mut c_void) -> c_int;
    fn xkb_compose_state_get_one_sym(state: *mut c_void) -> Keysym;
}

pub fn keysym_from_name(name: &str) -> Keysym {
    let Ok(cstr) = CString::new(name) else {
        return KEY_NO_SYMBOL;
    };
    unsafe { xkb_keysym_from_name(cstr.as_ptr(), 0) }
}

pub fn keysym_to_lower(sym: Keysym) -> Keysym {
    unsafe { xkb_keysym_to_lower(sym) }
}

pub fn keysym_to_char(sym: Keysym) -> Option<char> {
    let cp = unsafe { xkb_keysym_to_utf32(sym) };
    if cp == 0 { None } else { char::from_u32(cp) }
}

pub struct Xkb {
    ctx: *mut c_void,
    keymap: *mut c_void,
    state: *mut c_void,
    compose_table: *mut c_void,
    compose_state: *mut c_void,
    mod_ctrl: ModIndex,
    mod_alt: ModIndex,
    mod_shift: ModIndex,
    pub mods: u8,
}

impl Xkb {
    pub fn new() -> Result<Self, &'static str> {
        let ctx = unsafe { xkb_context_new(0) };
        if ctx.is_null() {
            return Err("failed to create xkb context");
        }
        Ok(Self {
            ctx,
            keymap: ptr::null_mut(),
            state: ptr::null_mut(),
            compose_table: ptr::null_mut(),
            compose_state: ptr::null_mut(),
            mod_ctrl: MOD_INVALID,
            mod_alt: MOD_INVALID,
            mod_shift: MOD_INVALID,
            mods: 0,
        })
    }

    pub fn load_keymap_from_fd(&mut self, fd: std::os::fd::RawFd, size: usize) {
        let map = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                fd,
                0,
            )
        };
        if map == libc::MAP_FAILED {
            return;
        }

        let keymap = unsafe {
            xkb_keymap_new_from_string(
                self.ctx,
                map as *const c_char,
                XKB_KEYMAP_FORMAT_TEXT_V1,
                0,
            )
        };
        unsafe { libc::munmap(map, size) };

        if keymap.is_null() {
            eprintln!("failed to compile keymap");
            return;
        }

        let state = unsafe { xkb_state_new(keymap) };
        if state.is_null() {
            eprintln!("failed to create XKB state");
            unsafe { xkb_keymap_unref(keymap) };
            return;
        }

        unsafe {
            if !self.keymap.is_null() {
                xkb_keymap_unref(self.keymap);
            }
            if !self.state.is_null() {
                xkb_state_unref(self.state);
            }
        }
        self.keymap = keymap;
        self.state = state;

        self.setup_compose();

        self.mod_ctrl = unsafe { xkb_keymap_mod_get_index(keymap, c"Control".as_ptr()) };
        self.mod_alt = unsafe { xkb_keymap_mod_get_index(keymap, c"Mod1".as_ptr()) };
        self.mod_shift = unsafe { xkb_keymap_mod_get_index(keymap, c"Shift".as_ptr()) };
    }

    fn setup_compose(&mut self) {
        let Ok(lang) = std::env::var("LANG") else {
            return;
        };
        let Ok(c_lang) = CString::new(lang.as_str()) else {
            return;
        };
        let table = unsafe { xkb_compose_table_new_from_locale(self.ctx, c_lang.as_ptr(), 0) };
        if table.is_null() {
            return;
        }
        let state = unsafe { xkb_compose_state_new(table, 0) };
        if state.is_null() {
            unsafe { xkb_compose_table_unref(table) };
            return;
        }
        unsafe {
            if !self.compose_table.is_null() {
                xkb_compose_table_unref(self.compose_table);
            }
            if !self.compose_state.is_null() {
                xkb_compose_state_unref(self.compose_state);
            }
        }
        self.compose_table = table;
        self.compose_state = state;
    }

    pub fn update_modifiers(&mut self, depressed: u32, latched: u32, locked: u32, group: u32) {
        if self.state.is_null() {
            return;
        }
        unsafe {
            xkb_state_update_mask(self.state, depressed, latched, locked, 0, 0, group);
        }
        let mut mods = 0u8;
        unsafe {
            if self.mod_alt != MOD_INVALID
                && xkb_state_mod_index_is_active(
                    self.state,
                    self.mod_alt,
                    XKB_STATE_MODS_EFFECTIVE,
                ) == 1
            {
                mods |= MOD_ALT;
            }
            if self.mod_ctrl != MOD_INVALID
                && xkb_state_mod_index_is_active(
                    self.state,
                    self.mod_ctrl,
                    XKB_STATE_MODS_EFFECTIVE,
                ) == 1
            {
                mods |= MOD_CTRL;
            }
            if self.mod_shift != MOD_INVALID
                && xkb_state_mod_index_is_active(
                    self.state,
                    self.mod_shift,
                    XKB_STATE_MODS_EFFECTIVE,
                ) == 1
            {
                mods |= MOD_SHIFT;
            }
        }
        self.mods = mods;
    }

    pub fn key_sym(&mut self, key: u32) -> Keysym {
        if self.state.is_null() {
            return KEY_NO_SYMBOL;
        }
        let sym = unsafe { xkb_state_key_get_one_sym(self.state, key + 8) };
        self.compose(sym)
    }

    fn compose(&mut self, sym: Keysym) -> Keysym {
        if self.compose_state.is_null() || sym == KEY_NO_SYMBOL {
            return sym;
        }
        unsafe {
            if xkb_compose_state_feed(self.compose_state, sym) != XKB_COMPOSE_FEED_ACCEPTED {
                return sym;
            }
            match xkb_compose_state_get_status(self.compose_state) {
                XKB_COMPOSE_COMPOSED => xkb_compose_state_get_one_sym(self.compose_state),
                XKB_COMPOSE_COMPOSING | XKB_COMPOSE_CANCELLED => KEY_NO_SYMBOL,
                XKB_COMPOSE_NOTHING | _ => sym,
            }
        }
    }

    pub fn key_repeats(&self, key: u32) -> bool {
        if self.keymap.is_null() {
            return false;
        }
        unsafe { xkb_keymap_key_repeats(self.keymap, key + 8) != 0 }
    }
}

impl Drop for Xkb {
    fn drop(&mut self) {
        unsafe {
            if !self.compose_state.is_null() {
                xkb_compose_state_unref(self.compose_state);
            }
            if !self.compose_table.is_null() {
                xkb_compose_table_unref(self.compose_table);
            }
            if !self.state.is_null() {
                xkb_state_unref(self.state);
            }
            if !self.keymap.is_null() {
                xkb_keymap_unref(self.keymap);
            }
            if !self.ctx.is_null() {
                xkb_context_unref(self.ctx);
            }
        }
    }
}

// Keep unused CStr warning away if not referenced directly.
const _: Option<&CStr> = None;
