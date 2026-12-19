//! JSON decoding with Lune's number semantics. The Luau runtime reads JSON (recorded clocks,
//! `--actions`, `--controls`, order dumps, session commands) through Lune's `serde.decode`, whose
//! serde_json parses floats with the fast path (`f64_from_parts`: the decimal significand as a u64,
//! extra digits dropped, then one multiply / divide by a power of ten), not the correctly rounded
//! one this crate enables (`float_roundtrip`). A 17-digit value such as Studio's
//! `24490.894583499998` lands one ulp apart, and a recorded clock's times with it: this decoder
//! reproduces Lune's values. Structure and strings are plain JSON (serde_json::Value, objects
//! without duplicate keys: the last one wins, as in a Luau table).

use std::borrow::Cow;

use mlua::{ffi, prelude::*};
use serde_json::{Map, Number, Value as Json};

/// Exact powers of ten `1e0..=1e308` matching `serde_json`'s fast-path `POW10` table.
const POW10: [f64; 309] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16, 1e17, 1e18, 1e19,
    1e20, 1e21, 1e22, 1e23, 1e24, 1e25, 1e26, 1e27, 1e28, 1e29, 1e30, 1e31, 1e32, 1e33, 1e34, 1e35, 1e36, 1e37, 1e38, 1e39,
    1e40, 1e41, 1e42, 1e43, 1e44, 1e45, 1e46, 1e47, 1e48, 1e49, 1e50, 1e51, 1e52, 1e53, 1e54, 1e55, 1e56, 1e57, 1e58, 1e59,
    1e60, 1e61, 1e62, 1e63, 1e64, 1e65, 1e66, 1e67, 1e68, 1e69, 1e70, 1e71, 1e72, 1e73, 1e74, 1e75, 1e76, 1e77, 1e78, 1e79,
    1e80, 1e81, 1e82, 1e83, 1e84, 1e85, 1e86, 1e87, 1e88, 1e89, 1e90, 1e91, 1e92, 1e93, 1e94, 1e95, 1e96, 1e97, 1e98, 1e99,
    1e100, 1e101, 1e102, 1e103, 1e104, 1e105, 1e106, 1e107, 1e108, 1e109, 1e110, 1e111, 1e112, 1e113, 1e114, 1e115, 1e116, 1e117, 1e118, 1e119,
    1e120, 1e121, 1e122, 1e123, 1e124, 1e125, 1e126, 1e127, 1e128, 1e129, 1e130, 1e131, 1e132, 1e133, 1e134, 1e135, 1e136, 1e137, 1e138, 1e139,
    1e140, 1e141, 1e142, 1e143, 1e144, 1e145, 1e146, 1e147, 1e148, 1e149, 1e150, 1e151, 1e152, 1e153, 1e154, 1e155, 1e156, 1e157, 1e158, 1e159,
    1e160, 1e161, 1e162, 1e163, 1e164, 1e165, 1e166, 1e167, 1e168, 1e169, 1e170, 1e171, 1e172, 1e173, 1e174, 1e175, 1e176, 1e177, 1e178, 1e179,
    1e180, 1e181, 1e182, 1e183, 1e184, 1e185, 1e186, 1e187, 1e188, 1e189, 1e190, 1e191, 1e192, 1e193, 1e194, 1e195, 1e196, 1e197, 1e198, 1e199,
    1e200, 1e201, 1e202, 1e203, 1e204, 1e205, 1e206, 1e207, 1e208, 1e209, 1e210, 1e211, 1e212, 1e213, 1e214, 1e215, 1e216, 1e217, 1e218, 1e219,
    1e220, 1e221, 1e222, 1e223, 1e224, 1e225, 1e226, 1e227, 1e228, 1e229, 1e230, 1e231, 1e232, 1e233, 1e234, 1e235, 1e236, 1e237, 1e238, 1e239,
    1e240, 1e241, 1e242, 1e243, 1e244, 1e245, 1e246, 1e247, 1e248, 1e249, 1e250, 1e251, 1e252, 1e253, 1e254, 1e255, 1e256, 1e257, 1e258, 1e259,
    1e260, 1e261, 1e262, 1e263, 1e264, 1e265, 1e266, 1e267, 1e268, 1e269, 1e270, 1e271, 1e272, 1e273, 1e274, 1e275, 1e276, 1e277, 1e278, 1e279,
    1e280, 1e281, 1e282, 1e283, 1e284, 1e285, 1e286, 1e287, 1e288, 1e289, 1e290, 1e291, 1e292, 1e293, 1e294, 1e295, 1e296, 1e297, 1e298, 1e299,
    1e300, 1e301, 1e302, 1e303, 1e304, 1e305, 1e306, 1e307, 1e308,
];

/// Decodes `text` as Lune's `serde.decode("json", text)` sees its numbers.
pub fn decode(text: &str) -> Result<Json, String> {
    let mut parser = Parser { bytes: text.as_bytes(), index: 0 };
    parser.skip_whitespace();
    let value = parser.value(0)?;
    parser.skip_whitespace();
    if parser.index != parser.bytes.len() {
        return Err(parser.error("trailing characters"));
    }
    Ok(value)
}

/// Decodes `text` directly into a Luau value without building an intermediate `serde_json::Value` tree,
/// preserving exact Lune number semantics (`f64_from_parts`), duplicate-key last-wins behavior, and error checks.
pub fn decode_to_lua(lua: &Lua, text: &str) -> Result<LuaValue, String> {
    let mut parse_err: Option<String> = None;
    let mut scratch: Vec<u8> = Vec::new();
    let val = unsafe {
        lua.exec_raw::<LuaValue>((), |state| {
            let mut parser = Parser { bytes: text.as_bytes(), index: 0 };
            parser.skip_whitespace();
            match parser.push_lua_value(state, 0, &mut scratch) {
                Ok(()) => {
                    parser.skip_whitespace();
                    if parser.index != parser.bytes.len() {
                        parse_err = Some(parser.error("trailing characters"));
                        ffi::lua_settop(state, 0);
                        ffi::lua_pushnil(state);
                    }
                }
                Err(err) => {
                    parse_err = Some(err);
                    ffi::lua_settop(state, 0);
                    ffi::lua_pushnil(state);
                }
            }
        })
    }
    .map_err(|e| e.to_string())?;
    if let Some(err) = parse_err {
        return Err(err);
    }
    Ok(val)
}

/// Encodes a Luau value directly into JSON without building an intermediate `serde_json::Value` tree.
pub fn encode_from_lua(lua: &Lua, val: &LuaValue, pretty: bool) -> LuaResult<String> {
    let mut out = Vec::with_capacity(256);
    let mut err: Option<String> = None;
    unsafe {
        lua.exec_raw::<()>(val.clone(), |state| {
            if let Err(e) = write_lua_json(state, 1, 0, pretty, &mut out) {
                err = Some(e);
            }
            ffi::lua_settop(state, 0);
        })?;
    }
    if let Some(e) = err {
        return Err(LuaError::runtime(e));
    }
    String::from_utf8(out).map_err(LuaError::external)
}

#[inline]
fn write_indent(out: &mut Vec<u8>, depth: usize) {
    out.push(b'\n');
    for _ in 0..depth {
        out.extend_from_slice(b"  ");
    }
}

fn write_json_str(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'"');
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let esc: Option<&[u8]> = match b {
            b'"' => Some(b"\\\""),
            b'\\' => Some(b"\\\\"),
            0x08 => Some(b"\\b"),
            0x0c => Some(b"\\f"),
            b'\n' => Some(b"\\n"),
            b'\r' => Some(b"\\r"),
            b'\t' => Some(b"\\t"),
            0x00..=0x1f => None,
            _ => continue,
        };
        if start < i {
            out.extend_from_slice(&bytes[start..i]);
        }
        if let Some(esc) = esc {
            out.extend_from_slice(esc);
        } else {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            out.extend_from_slice(&[b'\\', b'u', b'0', b'0', HEX[(b >> 4) as usize], HEX[(b & 0x0f) as usize]]);
        }
        start = i + 1;
    }
    if start < bytes.len() {
        out.extend_from_slice(&bytes[start..]);
    }
    out.push(b'"');
}

fn write_i64(out: &mut Vec<u8>, mut n: i64) {
    let mut buf = [0u8; 24];
    let mut pos = buf.len();
    let neg = n < 0;
    let mut u = if neg { n.wrapping_neg() as u64 } else { n as u64 };
    if u == 0 {
        out.push(b'0');
        return;
    }
    while u > 0 {
        pos -= 1;
        buf[pos] = b'0' + (u % 10) as u8;
        u /= 10;
    }
    if neg {
        pos -= 1;
        buf[pos] = b'-';
    }
    let _ = &mut n;
    out.extend_from_slice(&buf[pos..]);
}

unsafe fn write_lua_json(
    state: *mut ffi::lua_State,
    idx: std::ffi::c_int,
    depth: usize,
    pretty: bool,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    if depth > 128 {
        return Err("serde.encode: recursion limit exceeded".into());
    }
    unsafe {
        match ffi::lua_type(state, idx) {
            ffi::LUA_TNIL => out.extend_from_slice(b"null"),
            ffi::LUA_TBOOLEAN => {
                if ffi::lua_toboolean(state, idx) != 0 {
                    out.extend_from_slice(b"true");
                } else {
                    out.extend_from_slice(b"false");
                }
            }
            ffi::LUA_TNUMBER => {
                let n = ffi::lua_tonumber(state, idx);
                if !n.is_finite() {
                    out.extend_from_slice(b"null");
                } else if n.fract() == 0.0 && n >= (i64::MIN as f64) && n < (i64::MAX as f64) && n.to_bits() != (-0.0f64).to_bits() {
                    write_i64(out, n as i64);
                } else {
                    let num = Number::from_f64(n).ok_or_else(|| "serde.encode: invalid float".to_string())?;
                    let _ = serde_json::to_writer(&mut *out, &num);
                }
            }
            ffi::LUA_TSTRING => {
                let mut len = 0usize;
                let ptr = ffi::lua_tolstring(state, idx, &mut len) as *const u8;
                let raw = std::slice::from_raw_parts(ptr, len);
                match std::str::from_utf8(raw) {
                    Ok(s) => write_json_str(out, s.as_bytes()),
                    Err(_) => {
                        let lossy = String::from_utf8_lossy(raw);
                        write_json_str(out, lossy.as_bytes());
                    }
                }
            }
            ffi::LUA_TTABLE => {
                if ffi::lua_checkstack(state, 6) == 0 {
                    return Err("serde.encode: stack overflow".into());
                }
                let abs = if idx < 0 { ffi::lua_gettop(state) + idx + 1 } else { idx };
                let len = ffi::lua_objlen(state, abs) as usize;
                let mut count = 0usize;
                let mut all_array = true;
                ffi::lua_pushnil(state);
                while ffi::lua_next(state, abs) != 0 {
                    count += 1;
                    if all_array {
                        if ffi::lua_type(state, -2) == ffi::LUA_TNUMBER {
                            let k = ffi::lua_tonumber(state, -2);
                            if !(k.fract() == 0.0 && k >= 1.0 && (k as usize) <= len) {
                                all_array = false;
                            }
                        } else {
                            all_array = false;
                        }
                    }
                    ffi::lua_pop(state, 1);
                }
                if count == 0 {
                    out.extend_from_slice(b"[]");
                    return Ok(());
                }
                if all_array && count == len {
                    out.push(b'[');
                    for i in 1..=len {
                        if i > 1 {
                            out.push(b',');
                        }
                        if pretty {
                            write_indent(out, depth + 1);
                        }
                        ffi::lua_rawgeti_(state, abs, i as std::ffi::c_int);
                        let res = write_lua_json(state, -1, depth + 1, pretty, out);
                        ffi::lua_pop(state, 1);
                        res?;
                    }
                    if pretty {
                        write_indent(out, depth);
                    }
                    out.push(b']');
                    return Ok(());
                }
                // Object: collect encoded (key, value_json) pairs or sort keys first to match serde_json::Map (BTreeMap) order.
                // Encoding values into a single flat buffer indexed by (key, range) avoids holding many Lua stack slots.
                let mut entries: Vec<(String, usize, usize)> = Vec::with_capacity(count);
                let mut val_buf: Vec<u8> = Vec::with_capacity(count * 16);
                ffi::lua_pushnil(state);
                while ffi::lua_next(state, abs) != 0 {
                    let key_str = match ffi::lua_type(state, -2) {
                        ffi::LUA_TSTRING => {
                            let mut klen = 0usize;
                            let kptr = ffi::lua_tolstring(state, -2, &mut klen) as *const u8;
                            String::from_utf8_lossy(std::slice::from_raw_parts(kptr, klen)).into_owned()
                        }
                        ffi::LUA_TNUMBER => {
                            let n = ffi::lua_tonumber(state, -2);
                            if n.fract() == 0.0 && n >= (i64::MIN as f64) && n < (i64::MAX as f64) && n.to_bits() != (-0.0f64).to_bits() {
                                (n as i64).to_string()
                            } else {
                                n.to_string()
                            }
                        }
                        other => {
                            let tname = std::ffi::CStr::from_ptr(ffi::lua_typename(state, other)).to_string_lossy().into_owned();
                            ffi::lua_pop(state, 2);
                            return Err(format!("serde.encode: unsupported key type {tname}"));
                        }
                    };
                    let vstart = val_buf.len();
                    if let Err(e) = write_lua_json(state, -1, depth + 1, pretty, &mut val_buf) {
                        ffi::lua_pop(state, 2);
                        return Err(e);
                    }
                    let vend = val_buf.len();
                    entries.push((key_str, vstart, vend));
                    ffi::lua_pop(state, 1);
                }
                // Sort lexicographically by key (matching serde_json::Map's BTreeMap); keep last on duplicate stringified keys.
                if entries.len() > 1 {
                    entries.sort_by(|a, b| a.0.cmp(&b.0));
                }
                out.push(b'{');
                let mut written = 0usize;
                for i in 0..entries.len() {
                    if i + 1 < entries.len() && entries[i].0 == entries[i + 1].0 {
                        continue;
                    }
                    if written > 0 {
                        out.push(b',');
                    }
                    if pretty {
                        write_indent(out, depth + 1);
                    }
                    write_json_str(out, entries[i].0.as_bytes());
                    if pretty {
                        out.extend_from_slice(b": ");
                    } else {
                        out.push(b':');
                    }
                    out.extend_from_slice(&val_buf[entries[i].1..entries[i].2]);
                    written += 1;
                }
                if pretty && written > 0 {
                    write_indent(out, depth);
                }
                out.push(b'}');
            }
            other => {
                let tname = std::ffi::CStr::from_ptr(ffi::lua_typename(state, other)).to_string_lossy().into_owned();
                return Err(format!("serde.encode: unsupported value type {tname}"));
            }
        }
    }
    Ok(())
}

/// serde_json's `f64_from_parts` without `float_roundtrip`.
#[inline]
pub fn f64_from_parts(positive: bool, significand: u64, mut exponent: i32) -> Option<f64> {
    let mut f = significand as f64;
    loop {
        let index = exponent.unsigned_abs() as usize;
        if index <= 308 {
            let pow = pow10(index);
            if exponent >= 0 {
                f *= pow;
                if f.is_infinite() {
                    return None;
                }
            } else {
                f /= pow;
            }
            break;
        }
        if f == 0.0 {
            break;
        }
        if exponent >= 0 {
            return None;
        }
        f /= 1e308;
        exponent += 308;
    }
    Some(if positive { f } else { -f })
}

/// 10^index as the literal `1e<index>` (serde_json's POW10 table).
#[inline]
fn pow10(index: usize) -> f64 {
    POW10[index]
}

struct Parser<'a> {
    bytes: &'a [u8],
    index: usize,
}

impl<'a> Parser<'a> {
    fn error(&self, message: &str) -> String {
        format!("{message} at byte {}", self.index)
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.index).copied()
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.index += 1;
        }
    }

    fn expect(&mut self, literal: &[u8]) -> Result<(), String> {
        if self.bytes[self.index..].starts_with(literal) {
            self.index += literal.len();
            Ok(())
        } else {
            Err(self.error("invalid literal"))
        }
    }

    fn value(&mut self, depth: usize) -> Result<Json, String> {
        if depth > 128 {
            return Err(self.error("recursion limit exceeded"));
        }
        match self.peek() {
            Some(b'{') => {
                self.index += 1;
                let mut map = Map::new();
                self.skip_whitespace();
                if self.peek() == Some(b'}') {
                    self.index += 1;
                    return Ok(Json::Object(map));
                }
                loop {
                    self.skip_whitespace();
                    let key = self.string()?;
                    self.skip_whitespace();
                    self.expect(b":")?;
                    self.skip_whitespace();
                    let value = self.value(depth + 1)?;
                    map.insert(key, value);
                    self.skip_whitespace();
                    match self.peek() {
                        Some(b',') => self.index += 1,
                        Some(b'}') => {
                            self.index += 1;
                            return Ok(Json::Object(map));
                        }
                        _ => return Err(self.error("expected , or }")),
                    }
                }
            }
            Some(b'[') => {
                self.index += 1;
                let mut items = Vec::new();
                self.skip_whitespace();
                if self.peek() == Some(b']') {
                    self.index += 1;
                    return Ok(Json::Array(items));
                }
                loop {
                    self.skip_whitespace();
                    items.push(self.value(depth + 1)?);
                    self.skip_whitespace();
                    match self.peek() {
                        Some(b',') => self.index += 1,
                        Some(b']') => {
                            self.index += 1;
                            return Ok(Json::Array(items));
                        }
                        _ => return Err(self.error("expected , or ]")),
                    }
                }
            }
            Some(b'"') => Ok(Json::String(self.string()?)),
            Some(b't') => self.expect(b"true").map(|_| Json::Bool(true)),
            Some(b'f') => self.expect(b"false").map(|_| Json::Bool(false)),
            Some(b'n') => self.expect(b"null").map(|_| Json::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => Err(self.error("expected value")),
        }
    }

    #[inline]
    fn hex4(&mut self) -> Result<u32, String> {
        let digits = self.bytes.get(self.index..self.index + 4).ok_or_else(|| self.error("bad escape"))?;
        let text = std::str::from_utf8(digits).map_err(|_| self.error("bad escape"))?;
        let value = u32::from_str_radix(text, 16).map_err(|_| self.error("bad escape"))?;
        self.index += 4;
        Ok(value)
    }

    #[inline]
    fn string_cow<'b>(&mut self, scratch: &'b mut Vec<u8>) -> Result<Cow<'a, str>, String> {
        if self.peek() != Some(b'"') {
            return Err(self.error("expected string"));
        }
        self.index += 1;
        let start = self.index;
        let bytes = self.bytes;
        let mut i = start;
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'"' {
                self.index = i + 1;
                // SAFETY: `self.bytes` originates from a valid `&str`, and both `start` and `i` sit right after/at ASCII `"` bytes.
                let s = unsafe { std::str::from_utf8_unchecked(&bytes[start..i]) };
                return Ok(Cow::Borrowed(s));
            }
            if b == b'\\' {
                break;
            }
            i += 1;
        }
        if i >= bytes.len() {
            self.index = bytes.len();
            return Err(self.error("unterminated string"));
        }
        scratch.clear();
        scratch.extend_from_slice(&bytes[start..i]);
        self.index = i;
        loop {
            let Some(byte) = self.peek() else { return Err(self.error("unterminated string")) };
            self.index += 1;
            match byte {
                b'"' => break,
                b'\\' => {
                    let Some(escape) = self.peek() else { return Err(self.error("bad escape")) };
                    self.index += 1;
                    match escape {
                        b'"' => scratch.push(b'"'),
                        b'\\' => scratch.push(b'\\'),
                        b'/' => scratch.push(b'/'),
                        b'b' => scratch.push(8),
                        b'f' => scratch.push(12),
                        b'n' => scratch.push(b'\n'),
                        b'r' => scratch.push(b'\r'),
                        b't' => scratch.push(b'\t'),
                        b'u' => {
                            let mut code = self.hex4()?;
                            if (0xD800..0xDC00).contains(&code) && self.bytes[self.index..].starts_with(b"\\u") {
                                self.index += 2;
                                let low = self.hex4()?;
                                code = 0x10000 + ((code - 0xD800) << 10) + (low.wrapping_sub(0xDC00) & 0x3FF);
                            }
                            let character = char::from_u32(code).unwrap_or('\u{FFFD}');
                            let mut buffer = [0u8; 4];
                            scratch.extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
                        }
                        _ => return Err(self.error("bad escape")),
                    }
                }
                other => scratch.push(other),
            }
        }
        let s = std::str::from_utf8(scratch).map_err(|_| self.error("invalid UTF-8"))?;
        Ok(Cow::Owned(s.to_owned()))
    }

    fn string(&mut self) -> Result<String, String> {
        let mut scratch = Vec::new();
        Ok(self.string_cow(&mut scratch)?.into_owned())
    }

    #[inline]
    fn digit(&self) -> Option<u64> {
        self.peek().filter(u8::is_ascii_digit).map(|c| (c - b'0') as u64)
    }

    /// Parses a JSON number as an `f64` matching `decode` + `Number::as_f64` exactly.
    fn number_f64(&mut self) -> Result<f64, String> {
        let positive = if self.peek() == Some(b'-') {
            self.index += 1;
            false
        } else {
            true
        };
        let Some(first) = self.digit() else { return Err(self.error("invalid number")) };
        self.index += 1;
        let mut significand = first;
        let mut exponent: i32 = 0;
        let mut float = false;
        let mut overflowed = false;
        if first != 0 {
            while let Some(digit) = self.digit() {
                self.index += 1;
                if overflowed {
                    exponent += 1;
                    continue;
                }
                match significand.checked_mul(10).and_then(|v| v.checked_add(digit)) {
                    Some(next) => significand = next,
                    None => {
                        overflowed = true;
                        float = true;
                        exponent += 1;
                    }
                }
            }
        } else if self.digit().is_some() {
            return Err(self.error("invalid number"));
        }
        if self.peek() == Some(b'.') {
            self.index += 1;
            float = true;
            if self.digit().is_none() {
                return Err(self.error("invalid number"));
            }
            while let Some(digit) = self.digit() {
                self.index += 1;
                if overflowed {
                    continue;
                }
                match significand.checked_mul(10).and_then(|v| v.checked_add(digit)) {
                    Some(next) => {
                        significand = next;
                        exponent -= 1;
                    }
                    None => overflowed = true,
                }
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.index += 1;
            float = true;
            let positive_exp = match self.peek() {
                Some(b'+') => {
                    self.index += 1;
                    true
                }
                Some(b'-') => {
                    self.index += 1;
                    false
                }
                _ => true,
            };
            let Some(first) = self.digit() else { return Err(self.error("invalid number")) };
            self.index += 1;
            let mut exp = first as i32;
            let mut exp_overflow = false;
            while let Some(digit) = self.digit() {
                self.index += 1;
                match exp.checked_mul(10).and_then(|v| v.checked_add(digit as i32)) {
                    Some(next) => exp = next,
                    None => exp_overflow = true,
                }
            }
            if exp_overflow {
                if significand == 0 || !positive_exp {
                    return Ok(if positive { 0.0 } else { -0.0 });
                }
                return Err(self.error("number out of range"));
            }
            exponent = if positive_exp { exponent.saturating_add(exp) } else { exponent.saturating_sub(exp) };
        }
        if !float {
            if positive {
                return Ok(significand as f64);
            }
            let negative = (significand as i64).wrapping_neg();
            if negative >= 0 {
                let f = -(significand as f64);
                if !f.is_finite() {
                    return Err(self.error("invalid number"));
                }
                return Ok(f);
            }
            return Ok(negative as f64);
        }
        let value = f64_from_parts(positive, significand, exponent).ok_or_else(|| self.error("number out of range"))?;
        if !value.is_finite() {
            return Err(self.error("invalid number"));
        }
        Ok(value)
    }

    unsafe fn push_lua_value(&mut self, state: *mut ffi::lua_State, depth: usize, scratch: &mut Vec<u8>) -> Result<(), String> {
        if depth > 128 {
            return Err(self.error("recursion limit exceeded"));
        }
        unsafe {
            match self.peek() {
                Some(b'{') => {
                    self.index += 1;
                    if ffi::lua_checkstack(state, 4) == 0 {
                        return Err(self.error("Lua stack overflow"));
                    }
                    ffi::lua_createtable(state, 0, 0);
                    let tbl = ffi::lua_gettop(state);
                    self.skip_whitespace();
                    if self.peek() == Some(b'}') {
                        self.index += 1;
                        return Ok(());
                    }
                    loop {
                        self.skip_whitespace();
                        let key = self.string_cow(scratch)?;
                        ffi::lua_pushlstring_(state, key.as_ptr().cast(), key.len());
                        self.skip_whitespace();
                        self.expect(b":")?;
                        self.skip_whitespace();
                        self.push_lua_value(state, depth + 1, scratch)?;
                        ffi::lua_rawset(state, tbl);
                        self.skip_whitespace();
                        match self.peek() {
                            Some(b',') => self.index += 1,
                            Some(b'}') => {
                                self.index += 1;
                                return Ok(());
                            }
                            _ => return Err(self.error("expected , or }")),
                        }
                    }
                }
                Some(b'[') => {
                    self.index += 1;
                    if ffi::lua_checkstack(state, 4) == 0 {
                        return Err(self.error("Lua stack overflow"));
                    }
                    ffi::lua_createtable(state, 0, 0);
                    let tbl = ffi::lua_gettop(state);
                    self.skip_whitespace();
                    if self.peek() == Some(b']') {
                        self.index += 1;
                        return Ok(());
                    }
                    let mut idx: std::ffi::c_int = 1;
                    loop {
                        self.skip_whitespace();
                        self.push_lua_value(state, depth + 1, scratch)?;
                        ffi::lua_rawseti_(state, tbl, idx);
                        idx += 1;
                        self.skip_whitespace();
                        match self.peek() {
                            Some(b',') => self.index += 1,
                            Some(b']') => {
                                self.index += 1;
                                return Ok(());
                            }
                            _ => return Err(self.error("expected , or ]")),
                        }
                    }
                }
                Some(b'"') => {
                    let s = self.string_cow(scratch)?;
                    ffi::lua_pushlstring_(state, s.as_ptr().cast(), s.len());
                    Ok(())
                }
                Some(b't') => {
                    self.expect(b"true")?;
                    ffi::lua_pushboolean(state, 1);
                    Ok(())
                }
                Some(b'f') => {
                    self.expect(b"false")?;
                    ffi::lua_pushboolean(state, 0);
                    Ok(())
                }
                Some(b'n') => {
                    self.expect(b"null")?;
                    ffi::lua_pushnil(state);
                    Ok(())
                }
                Some(b'-' | b'0'..=b'9') => {
                    let n = self.number_f64()?;
                    ffi::lua_pushnumber(state, n);
                    Ok(())
                }
                _ => Err(self.error("expected value")),
            }
        }
    }

    fn number(&mut self) -> Result<Json, String> {
        let positive = if self.peek() == Some(b'-') {
            self.index += 1;
            false
        } else {
            true
        };
        let Some(first) = self.digit() else { return Err(self.error("invalid number")) };
        self.index += 1;
        let mut significand = first;
        let mut exponent: i32 = 0;
        let mut float = false;
        let mut overflowed = false;
        if first != 0 {
            while let Some(digit) = self.digit() {
                self.index += 1;
                if overflowed {
                    exponent += 1;
                    continue;
                }
                match significand.checked_mul(10).and_then(|v| v.checked_add(digit)) {
                    Some(next) => significand = next,
                    None => {
                        // parse_long_integer: further digits only scale
                        overflowed = true;
                        float = true;
                        exponent += 1;
                    }
                }
            }
        } else if self.digit().is_some() {
            return Err(self.error("invalid number"));
        }
        if self.peek() == Some(b'.') {
            self.index += 1;
            float = true;
            if self.digit().is_none() {
                return Err(self.error("invalid number"));
            }
            while let Some(digit) = self.digit() {
                self.index += 1;
                if overflowed {
                    continue;
                }
                match significand.checked_mul(10).and_then(|v| v.checked_add(digit)) {
                    Some(next) => {
                        significand = next;
                        exponent -= 1;
                    }
                    // parse_decimal_overflow: the rest of the digits are dropped
                    None => overflowed = true,
                }
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.index += 1;
            float = true;
            let positive_exp = match self.peek() {
                Some(b'+') => {
                    self.index += 1;
                    true
                }
                Some(b'-') => {
                    self.index += 1;
                    false
                }
                _ => true,
            };
            let Some(first) = self.digit() else { return Err(self.error("invalid number")) };
            self.index += 1;
            let mut exp = first as i32;
            let mut exp_overflow = false;
            while let Some(digit) = self.digit() {
                self.index += 1;
                match exp.checked_mul(10).and_then(|v| v.checked_add(digit as i32)) {
                    Some(next) => exp = next,
                    None => exp_overflow = true,
                }
            }
            if exp_overflow {
                // parse_exponent_overflow: 0 for a zero significand or a negative exponent
                if significand == 0 || !positive_exp {
                    return Ok(Json::Number(Number::from_f64(if positive { 0.0 } else { -0.0 }).unwrap()));
                }
                return Err(self.error("number out of range"));
            }
            exponent = if positive_exp { exponent.saturating_add(exp) } else { exponent.saturating_sub(exp) };
        }
        if !float {
            if positive {
                return Ok(Json::Number(Number::from(significand)));
            }
            let negative = (significand as i64).wrapping_neg();
            if negative >= 0 {
                return Ok(Json::Number(Number::from_f64(-(significand as f64)).ok_or_else(|| self.error("invalid number"))?));
            }
            return Ok(Json::Number(Number::from(negative)));
        }
        let value = f64_from_parts(positive, significand, exponent).ok_or_else(|| self.error("number out of range"))?;
        Number::from_f64(value).map(Json::Number).ok_or_else(|| self.error("invalid number"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lune_float_parsing() {
        // 17 significant digits: the u64 significand is not exact in f64 (Lune's value, not the
        // correctly rounded one)
        let value = decode("[24490.894583499998, 24490.894913599997, 0.016666666666666666, 1e-3, -2, 5, 1.5e3]").unwrap();
        let numbers: Vec<f64> = value.as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
        assert_eq!(numbers[0], 24490894583499998u64 as f64 / 1e12);
        assert_ne!(numbers[0], 24490.894583499998f64);
        assert_eq!(-(numbers[1] - numbers[0]) / 2.0, -0.00016504999803146347);
        assert_eq!(numbers[2], 16666666666666666u64 as f64 / 1e18);
        assert_eq!(&numbers[3..], &[0.001, -2.0, 5.0, 1500.0]);
        let text = decode(r#"{"a":"xé\n","b":[true,false,null],"c":{}}"#).unwrap();
        assert_eq!(text["a"], "xé\n");
        assert_eq!(text["b"][2], Json::Null);
    }

    #[test]
    fn pow10_table_matches_parsed_literals() {
        for i in 0..=308 {
            let expected: f64 = format!("1e{i}").parse().unwrap();
            assert_eq!(pow10(i).to_bits(), expected.to_bits(), "1e{i} mismatch");
        }
    }

    #[test]
    fn direct_lua_json_roundtrip_and_parity() {
        let lua = Lua::new();
        let sample = r#"{"a":"xé\n\"\\","b":[1,24490.894583499998,true,false,null],"c":{"z":1,"a":-0.5},"dup":1,"dup":2}"#;
        let val = decode_to_lua(&lua, sample).unwrap();
        let tbl = match &val {
            LuaValue::Table(t) => t,
            other => panic!("expected table, got {other:?}"),
        };
        assert_eq!(tbl.get::<String>("a").unwrap(), "xé\n\"\\");
        assert_eq!(tbl.get::<f64>("dup").unwrap(), 2.0);
        let b: LuaTable = tbl.get("b").unwrap();
        assert_eq!(b.raw_get::<f64>(2).unwrap(), 24490894583499998u64 as f64 / 1e12);
        let encoded_compact = encode_from_lua(&lua, &val, false).unwrap();
        let encoded_pretty = encode_from_lua(&lua, &val, true).unwrap();
        assert_eq!(decode(&encoded_compact).unwrap(), decode(&encoded_pretty).unwrap());
        assert!(decode_to_lua(&lua, "{bad}").is_err());
        assert!(decode_to_lua(&lua, "123 trailing").is_err());
    }

    #[test]
    fn encode_i64_boundary_keys_and_values() {
        let lua = Lua::new();
        let val: LuaValue = lua.load(r#"return { [2^63] = "a" }"#).eval().unwrap();
        let encoded = encode_from_lua(&lua, &val, false).unwrap();
        let expected_key = (9223372036854775808.0_f64).to_string();
        assert_eq!(encoded, format!(r#"{{"{expected_key}":"a"}}"#));
        assert!(!encoded.contains("9223372036854775807"), "must not saturate 2^63 to i64::MAX: {encoded}");

        // Value path must also avoid saturating 2^63 to i64::MAX.
        let val_num: LuaValue = lua.load("return { v = 2^63 }").eval().unwrap();
        let encoded_num = encode_from_lua(&lua, &val_num, false).unwrap();
        assert!(!encoded_num.contains("9223372036854775807"), "value must not saturate 2^63: {encoded_num}");
        let decoded = decode(&encoded_num).unwrap();
        assert_eq!(decoded["v"].as_f64(), Some(9223372036854775808.0_f64));

        // Exact i64 boundaries below 2^63 (i64::MIN and 2^63 - 1024) still format as integers.
        let exact_keys: LuaValue = lua.load(r#"return { [-2^63] = "min", [2^63 - 1024] = "max" }"#).eval().unwrap();
        let encoded_exact = encode_from_lua(&lua, &exact_keys, false).unwrap();
        assert_eq!(encoded_exact, r#"{"-9223372036854775808":"min","9223372036854774784":"max"}"#);
    }
}
