//! Keep Python UTF-8 behavior unchanged. Native tools often write the Windows
//! console code page to redirected streams. Decide independently for each pipe.
use std::borrow::Cow;
use windows_sys::Win32::Globalization::{
    CP_UTF8, CPINFO, GetCPInfo, GetOEMCP, MultiByteToWideChar,
};

pub struct Decoder {
    fallback: u32,
    legacy: Option<CPINFO>,
}

impl Decoder {
    pub fn new(native: bool) -> Self {
        Self {
            fallback: if native {
                unsafe { GetOEMCP() }
            } else {
                CP_UTF8
            },
            legacy: None,
        }
    }

    pub fn read<'a>(&mut self, bytes: &'a [u8], eof: bool) -> (Cow<'a, str>, usize) {
        if self.fallback == CP_UTF8 {
            return crate::host::decode(bytes, eof);
        }
        if self.legacy.is_none() {
            match std::str::from_utf8(bytes) {
                Ok(value) => return (Cow::Borrowed(value), bytes.len()),
                Err(e) if !eof && e.error_len().is_none() => {
                    return crate::host::decode(bytes, false);
                }
                Err(_) => {}
            }
            let mut info = CPINFO::default();
            // SAFETY: info is a writable CPINFO for the requested console page.
            if unsafe { GetCPInfo(self.fallback, &mut info) } == 0 {
                self.fallback = CP_UTF8;
                return crate::host::decode(bytes, eof);
            }
            self.legacy = Some(info);
        }
        if bytes.is_ascii() {
            return (
                Cow::Borrowed(std::str::from_utf8(bytes).unwrap()),
                bytes.len(),
            );
        }
        let mut n = bytes.len();
        let info = self.legacy.as_ref().unwrap();
        if !eof && info.MaxCharSize == 2 && bytes.last().is_some_and(|&b| b >= 128) {
            // Check actual character boundaries: a trail byte can itself be in
            // the lead range of CP936. Hold at most one byte for the next read.
            let mut i = 0;
            while i < n {
                let b = bytes[i];
                i += 1;
                if b >= 128
                    && info
                        .LeadByte
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .any(|r| r[0] <= b && b <= r[1])
                {
                    i += 1;
                }
            }
            if i > n {
                n -= 1;
            }
        }
        if n == 0 {
            return (Cow::Borrowed(""), 0);
        }
        let mut text = vec![0u16; n];
        // SAFETY: input and output have n units available; native reads are bounded.
        let len = unsafe {
            MultiByteToWideChar(
                self.fallback,
                0,
                bytes.as_ptr(),
                n as i32,
                text.as_mut_ptr(),
                n as i32,
            )
        };
        if len == 0 {
            return crate::host::decode(bytes, eof);
        }
        (
            Cow::Owned(String::from_utf16_lossy(&text[..len as usize])),
            n,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn utf8_first_and_cp936_preserves_split_bytes() {
        let mut d = Decoder {
            fallback: 936,
            legacy: None,
        };
        assert_eq!(d.read("启动".as_bytes(), false).0, "启动");
        let (s, n) = d.read(&[0xd6, 0xd0, 0xce], false);
        assert_eq!((s.as_ref(), n), ("中", 2));
        let (s, n) = d.read(&[0xce, 0xc4, b'!'], true);
        assert_eq!((s.as_ref(), n), ("文!", 3));
        let mut py = Decoder::new(false);
        assert_eq!(py.read(&[0xff], true).0, "�");
    }
}
