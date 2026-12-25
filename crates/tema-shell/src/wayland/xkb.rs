use std::os::fd::{AsRawFd, OwnedFd};

use xkbcommon::xkb;

struct MmapGuard {
    ptr: *mut libc::c_void,
    len: usize,
}

impl Drop for MmapGuard {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr, self.len);
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct KeyModifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub logo: bool,
}

pub struct ClientXkb {
    ctx: xkb::Context,
    state: Option<xkb::State>,
}

impl Default for ClientXkb {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientXkb {
    pub fn new() -> Self {
        Self { ctx: xkb::Context::new(xkb::CONTEXT_NO_FLAGS), state: None }
    }

    pub fn load_keymap_fd(&mut self, fd: OwnedFd, size: u32) -> Result<(), String> {
        if size == 0 {
            return Err("empty keymap".to_string());
        }

        let len = size as usize;
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(format!("mmap keymap failed: {}", std::io::Error::last_os_error()));
        }
        let _guard = MmapGuard { ptr, len };

        let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
        let text =
            std::str::from_utf8(bytes).map_err(|e| format!("invalid UTF-8 in keymap: {e}"))?;
        let trimmed = text.trim_end_matches('\0');
        if trimmed.contains('\0') {
            return Err("keymap contains an interior NUL byte".to_string());
        }

        let keymap = xkb::Keymap::new_from_string(
            &self.ctx,
            trimmed.to_string(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or_else(|| "failed to compile XKB keymap".to_string())?;

        self.state = Some(xkb::State::new(&keymap));
        Ok(())
    }

    pub fn update_modifiers(&mut self, depressed: u32, latched: u32, locked: u32, group: u32) {
        if let Some(state) = &mut self.state {
            state.update_mask(depressed, latched, locked, 0, 0, group);
        }
    }

    pub fn decode_key(&self, keycode_evdev: u32) -> (u32, String) {
        let Some(state) = &self.state else {
            return (0, String::new());
        };
        let keycode: xkb::Keycode = keycode_evdev.saturating_add(8).into();
        let keysym = state.key_get_one_sym(keycode).raw();
        let utf8 = state.key_get_utf8(keycode);
        (keysym, utf8)
    }

    pub fn modifiers(&self) -> KeyModifiers {
        let Some(state) = &self.state else {
            return KeyModifiers::default();
        };
        KeyModifiers {
            ctrl: state.mod_name_is_active(xkb::MOD_NAME_CTRL, xkb::STATE_MODS_EFFECTIVE),
            alt: state.mod_name_is_active(xkb::MOD_NAME_ALT, xkb::STATE_MODS_EFFECTIVE),
            shift: state.mod_name_is_active(xkb::MOD_NAME_SHIFT, xkb::STATE_MODS_EFFECTIVE),
            logo: state.mod_name_is_active(xkb::MOD_NAME_LOGO, xkb::STATE_MODS_EFFECTIVE),
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::{ClientXkb, KeyModifiers},
        nix::sys::memfd::{memfd_create, MFdFlags},
        std::{
            ffi::CStr,
            fs::File,
            io::{Seek, SeekFrom, Write},
            os::fd::OwnedFd,
        },
        xkbcommon::xkb,
    };

    fn memfd_with_bytes(bytes: &[u8]) -> OwnedFd {
        let fd =
            memfd_create(CStr::from_bytes_with_nul(b"xkb-test\0").unwrap(), MFdFlags::MFD_CLOEXEC)
                .unwrap();
        let mut file = File::from(fd);
        file.write_all(bytes).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        OwnedFd::from(file)
    }

    #[test]
    fn xkb_decodes_us_keymap_keysyms_and_utf8() {
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap =
            xkb::Keymap::new_from_names(&ctx, "", "", "us", "", None, xkb::KEYMAP_COMPILE_NO_FLAGS)
                .unwrap();
        let mut keymap_bytes = keymap
            .get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)
            .into_bytes();
        keymap_bytes.push(0);

        let fd = memfd_with_bytes(&keymap_bytes);
        let mut client_xkb = ClientXkb::new();
        client_xkb
            .load_keymap_fd(fd, u32::try_from(keymap_bytes.len()).unwrap())
            .unwrap();

        // Evdev key 30 is 'a' on US QWERTY, key 1 is Escape.
        let (sym_a, utf8_a) = client_xkb.decode_key(30);
        assert_eq!(sym_a, xkb::keysyms::KEY_a);
        assert_eq!(utf8_a, "a");

        // Shift modifier (bit 0 in standard XKB) produces 'A'.
        client_xkb.update_modifiers(1, 0, 0, 0);
        let (sym_shift_a, utf8_shift_a) = client_xkb.decode_key(30);
        assert_eq!(sym_shift_a, xkb::keysyms::KEY_A);
        assert_eq!(utf8_shift_a, "A");

        let (sym_esc, _) = client_xkb.decode_key(1);
        assert_eq!(sym_esc, xkb::keysyms::KEY_Escape);
        assert_eq!(sym_esc, 0xff1b);
    }

    #[test]
    fn xkb_rejects_interior_nul_without_panicking() {
        let bytes = b"xkb_keymap {\0interior_nul };\0";
        let fd = memfd_with_bytes(bytes);
        let mut client_xkb = ClientXkb::new();
        let err = client_xkb
            .load_keymap_fd(fd, u32::try_from(bytes.len()).unwrap())
            .unwrap_err();
        assert!(err.contains("NUL"));

        let empty_fd = memfd_with_bytes(b"");
        let empty_err = client_xkb.load_keymap_fd(empty_fd, 0).unwrap_err();
        assert!(empty_err.contains("empty"));
    }

    #[test]
    fn xkb_tracks_ctrl_alt_shift_and_logo_modifiers() {
        let mut client_xkb = ClientXkb::new();
        assert_eq!(client_xkb.modifiers(), KeyModifiers::default());

        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap =
            xkb::Keymap::new_from_names(&ctx, "", "", "us", "", None, xkb::KEYMAP_COMPILE_NO_FLAGS)
                .unwrap();
        let mut keymap_bytes = keymap
            .get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)
            .into_bytes();
        keymap_bytes.push(0);

        let fd = memfd_with_bytes(&keymap_bytes);
        client_xkb
            .load_keymap_fd(fd, u32::try_from(keymap_bytes.len()).unwrap())
            .unwrap();
        assert_eq!(client_xkb.modifiers(), KeyModifiers::default());

        let shift_bit = 1u32 << keymap.mod_get_index(xkb::MOD_NAME_SHIFT);
        let ctrl_bit = 1u32 << keymap.mod_get_index(xkb::MOD_NAME_CTRL);
        let alt_bit = 1u32 << keymap.mod_get_index(xkb::MOD_NAME_ALT);
        let logo_bit = 1u32 << keymap.mod_get_index(xkb::MOD_NAME_LOGO);

        client_xkb.update_modifiers(shift_bit, 0, 0, 0);
        assert_eq!(client_xkb.modifiers(), KeyModifiers { shift: true, ..KeyModifiers::default() });

        client_xkb.update_modifiers(ctrl_bit, 0, 0, 0);
        assert_eq!(client_xkb.modifiers(), KeyModifiers { ctrl: true, ..KeyModifiers::default() });

        client_xkb.update_modifiers(alt_bit, 0, 0, 0);
        assert_eq!(client_xkb.modifiers(), KeyModifiers { alt: true, ..KeyModifiers::default() });

        client_xkb.update_modifiers(logo_bit, 0, 0, 0);
        assert_eq!(client_xkb.modifiers(), KeyModifiers { logo: true, ..KeyModifiers::default() });

        client_xkb.update_modifiers(ctrl_bit | shift_bit, alt_bit, logo_bit, 0);
        assert_eq!(
            client_xkb.modifiers(),
            KeyModifiers { ctrl: true, alt: true, shift: true, logo: true }
        );

        client_xkb.update_modifiers(0, 0, 0, 0);
        assert_eq!(client_xkb.modifiers(), KeyModifiers::default());
    }
}
