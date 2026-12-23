# `tema` D-Bus Wire Plan — Replace `dbus-message-parser` with Zero-Dep `src/dbus_wire.rs`

Replace the unmaintained `dbus-message-parser` crate (which pins `bytes < 1.2.0` and blocks `zbus 6.8.0` in the workspace `Cargo.lock`) with a clean, zero-dependency, pure-Rust D-Bus binary wire encoder/decoder in `src/dbus_wire.rs` (Option A: ergonomic `Message` + `Value` AST with plain `&str`/`String` headers and fluent builders), and migrate `src/dbus.rs` + its unit tests to use it.

## Prerequisites

- Base branch: `tema-shell` (`111844e`, M1 + M2a + M2b + M3a + M4 + M5a + M9 complete).
- Existing callers: `dbus-message-parser` is used **only** in `src/dbus.rs` and `Cargo.toml`; `bytes 1.1.0` in `Cargo.lock` is **only** pulled by `dbus-message-parser`.

## Read first

- `Cargo.toml` (`dbus-message-parser = "4"`)
- `src/main.rs` (`mod dbus;` at line 180; binary-only crate with `#![allow(dead_code)]`)
- `src/dbus.rs` (all `dbus_message_parser` usages & unit tests)

## What it is, and what it is not

**What works when done:**
- `src/dbus_wire.rs`: complete, zero-dependency D-Bus wire protocol v1 encoder & decoder:
  - Endianness: encodes little-endian (`b'l'`), decodes both little-endian (`b'l'`) and big-endian (`b'B'`).
  - All standard D-Bus wire types: `Byte(u8)`, `Boolean(bool)`, `Int16(i16)`, `Uint16(u16)`, `Int32(i32)`, `Uint32(u32)`, `Int64(i64)`, `Uint64(u64)`, `Double(f64)`, `String(String)`, `ObjectPath(String)`, `Signature(String)`, `UnixFd(u32)`, `Array { elem_sig: String, items: Vec<Value> }`, `Struct(Vec<Value>)`, `DictEntry(Box<Value>, Box<Value>)`, `Variant(Box<Value>)`.
  - Exact D-Bus alignment & validation rules (`1/2/4/8` bytes, `g` <= 255 bytes, checked length arithmetic, interior NUL rejection, non-zero serial, duplicate/typed header field validation, nesting depth <= 64).
  - Plain `String`/`&str` header fields (no panicky `try_into().unwrap()` wrappers!), validated on encode.
  - Fluent constructors & builders (`Message::method_call`, `Message::property_get`, `Message::signal`, `Message::method_return`, `Message::error`, `Message::unknown_member`, `.with_serial()`, `.set_serial()`, `.with_sender()`, `.with_unix_fds()`, `.arg()`, `.add_value()`).
  - `Message::decode(bytes: &[u8]) -> Result<(Message, usize), WireError>` taking a plain `&[u8]` slice (zero `BytesMut` copy!).
- `src/dbus.rs` migrated completely to `crate::dbus_wire`; `dbus-message-parser` removed from `Cargo.toml` and `Cargo.lock` (eliminating `bytes 1.1.0` completely and unblocking `zbus 6.8.0` for M5b!).

**What is out of scope:**
- Changing `tema`'s `io_uring` D-Bus transport or session/logind state machine behavior.

## Versions

Zero new dependencies. Removes `dbus-message-parser = "4"` from root `Cargo.toml`.

## Dependency graph

- **Phase 1** (Implement `src/dbus_wire.rs` with comprehensive round-trip, alignment, endianness, and error unit tests)
  - Touches: `src/dbus_wire.rs` (create), `src/main.rs` (declare `mod dbus_wire;` alongside `mod dbus;`)
- **Phase 2** (Migrate `src/dbus.rs` to `crate::dbus_wire` and remove `dbus-message-parser` from `Cargo.toml` & `Cargo.lock`) — depends on Phase 1
  - Touches: `Cargo.toml`, `Cargo.lock`, `src/dbus.rs`

---

## Phase 1: Pure-Rust D-Bus wire codec (`src/dbus_wire.rs`)

- **Goal:** Implement `src/dbus_wire.rs` with complete D-Bus v1 binary encoding/decoding, strict wire validation, alignment, endianness support, and ergonomic `Message` / `Value` APIs.
- **Edit:**
  - `src/dbus_wire.rs` (create)
  - `src/main.rs` (declare `mod dbus_wire;` right next to `mod dbus;`)

### Contracts

In `src/dbus_wire.rs`:
```rust
pub const FLAG_NO_REPLY_EXPECTED: u8 = 0x01;
pub const MAX_MESSAGE_SIZE: usize = 128 * 1024 * 1024;
pub const MAX_ARRAY_SIZE: usize = 64 * 1024 * 1024;
pub const MAX_SIGNATURE_LEN: usize = 255;
pub const MAX_NESTING_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WireError {
    #[error("incomplete dbus message: need {needed} bytes, have {have}")]
    Incomplete { needed: usize, have: usize },
    #[error("invalid endianness byte: 0x{0:02x}")]
    InvalidEndian(u8),
    #[error("invalid message type: {0}")]
    InvalidMessageType(u8),
    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(u8),
    #[error("invalid utf-8 in dbus string")]
    InvalidUtf8,
    #[error("missing NUL terminator in dbus string/signature")]
    MissingNul,
    #[error("interior NUL byte in dbus string/signature")]
    InteriorNul,
    #[error("invalid dbus signature: {0}")]
    InvalidSignature(String),
    #[error("invalid dbus boolean value: {0}")]
    InvalidBoolean(u32),
    #[error("invalid dbus header field: {0}")]
    InvalidHeader(&'static str),
    #[error("dbus message exceeds maximum size")]
    MessageTooLarge,
    #[error("dbus nesting depth exceeds maximum")]
    NestingTooDeep,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MessageType {
    MethodCall = 1,
    MethodReturn = 2,
    Error = 3,
    Signal = 4,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Byte(u8),
    Boolean(bool),
    Int16(i16),
    Uint16(u16),
    Int32(i32),
    Uint32(u32),
    Int64(i64),
    Uint64(u64),
    Double(f64),
    String(String),
    ObjectPath(String),
    Signature(String),
    UnixFd(u32),
    /// Element signature (e.g. `"s"`, `"{sv}"`) + elements.
    Array { elem_sig: String, items: Vec<Value> },
    Struct(Vec<Value>),
    DictEntry(Box<Value>, Box<Value>),
    Variant(Box<Value>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub kind: MessageType,
    pub flags: u8,
    pub serial: u32,
    pub path: Option<String>,
    pub interface: Option<String>,
    pub member: Option<String>,
    pub error_name: Option<String>,
    pub reply_serial: Option<u32>,
    pub destination: Option<String>,
    pub sender: Option<String>,
    pub unix_fds: Option<u32>,
    pub body: Vec<Value>,
}
```
Ergonomic methods on `Message`:
- Constructors (all default `serial: 1`; `flags: 0` for `method_call` / `property_get`, `flags: FLAG_NO_REPLY_EXPECTED` for `signal` / `method_return` / `error`):
  - `pub fn method_call(destination: impl Into<String>, path: impl Into<String>, interface: impl Into<String>, member: impl Into<String>) -> Self`
  - `pub fn property_get(destination: impl Into<String>, path: impl Into<String>, interface: impl Into<String>, property: impl Into<String>) -> Self` (builds `org.freedesktop.DBus.Properties.Get` with `[Value::String(interface), Value::String(property)]`)
  - `pub fn signal(path: impl Into<String>, interface: impl Into<String>, member: impl Into<String>) -> Self`
  - `pub fn method_return(reply_serial: u32, destination: Option<String>) -> Self`
  - `pub fn error(reply_serial: u32, error_name: impl Into<String>, destination: Option<String>) -> Self`
  - `pub fn unknown_member(&self) -> Option<Message>`: if `let Some(member) = self.member.as_deref()`, returns `Some(Message::error(self.serial, "org.freedesktop.DBus.Error.UnknownMember", self.sender.clone()).arg(format!("does not have a member {member}")))`, else `None`.
- Fluent builders & mutation:
  - `pub fn with_serial(mut self, serial: u32) -> Self`
  - `pub fn set_serial(&mut self, serial: u32)`
  - `pub fn with_sender(mut self, sender: impl Into<String>) -> Self`
  - `pub fn with_unix_fds(mut self, count: u32) -> Self`
  - `pub fn add_value(&mut self, value: Value)`
  - `pub fn arg(mut self, value: impl Into<Value>) -> Self` (`From<bool>`, `From<u8>`, `From<u32>`, `From<i32>`, `From<u64>`, `From<String>`, `From<&str>` for `Value`)
- Accessors:
  - `pub fn body(&self) -> &[Value]`
  - `pub fn path(&self) -> Option<&str>`, `interface(&self) -> Option<&str>`, `member(&self) -> Option<&str>`, `error_name(&self) -> Option<&str>`, `sender(&self) -> Option<&str>`, `destination(&self) -> Option<&str>`, `reply_serial(&self) -> Option<u32>`, `unix_fds(&self) -> Option<u32>`, `serial(&self) -> u32`
- Helper constructors on `Value`:
  - `Value::string_array(items: Vec<String>) -> Value` (`elem_sig: "s"`)
  - `Value::dict_sv(entries: Vec<(String, Value)>) -> Value` (`elem_sig: "{sv}"`, items of `Value::DictEntry(Box::new(Value::String(k)), Box::new(Value::Variant(Box::new(v))))`)

Exact D-Bus v1 wire invariants (enforced on `encode()` and `decode()`):
- **Serial:** `serial == 0` returns `Err(WireError::InvalidHeader("zero serial"))` on both `encode()` and `decode()`.
- **Signatures (`g`):** length must be `<= MAX_SIGNATURE_LEN` (`255`) everywhere (body signature, `Value::Signature`, `Value::Variant` inner signature); reject interior NULs (`WireError::InteriorNul`). `Variant` signature must be exactly one complete type; empty struct `()` is rejected; `DictEntry` `{kv}` is only valid as direct element of `Array` (`a{kv}`) with a basic key type `k`; on `encode()`, verify every item in `Value::Array` matches `elem_sig`.
- **Strings & header validation:** reject interior `\0` in all strings/paths/signatures on encode & decode; on `encode()`, validate `ObjectPath` (starts with `'/'`, no `"//"`, no trailing `'/'` unless `"/"`, ASCII `[A-Za-z0-9_/]`), `Interface`/`ErrorName` (contains `'.'`, non-empty segments `[A-Za-z_][A-Za-z0-9_]*`), and `Member` (non-empty `[A-Za-z_][A-Za-z0-9_]*`).
- **Header fields (`a(yv)`):** on `decode()`, reject duplicate field codes and verify exact variant types for codes `1..=9` (`PATH=o`, `INTERFACE=s`, `MEMBER=s`, `ERROR_NAME=s`, `REPLY_SERIAL=u`, `DESTINATION=s`, `SENDER=s`, `SIGNATURE=g`, `UNIX_FDS=u`), ignoring unknown field codes cleanly per D-Bus spec.
- **Lengths & alignment:** compute `align8(fields_len)` and `total = 16 + align8(fields_len) + body_len` with checked `usize` arithmetic (`WireError::MessageTooLarge` on overflow or `> MAX_MESSAGE_SIZE` or `fields_len > MAX_ARRAY_SIZE`); enforce array byte length `<= MAX_ARRAY_SIZE` (and note the array length `u32` excludes the pre-element alignment padding, so an empty `a(tu)` writes `0u32` followed by 4 NUL padding bytes to align to 8 with length `0`).
- **Body completeness:** if header field `8` (`SIGNATURE`) is absent, `body_len` must be `0`; after decoding all values in the body signature, `cursor` must equal `body_end`.
- **`UnixFd`:** `decode()` does **not** require `unix_fds` header validation inside `dbus_wire` (so unit tests can construct `Value::UnixFd(0)` freely, while `DbusReader` in `src/dbus.rs` validates `nfds as usize <= self.fds.len()` before draining!).

### Steps

1. Declare `mod dbus_wire;` alongside `mod dbus;` in `src/main.rs`.
2. Implement `src/dbus_wire.rs` with full signature parser, alignment helpers, little/big-endian reader, little-endian writer, and `Message`/`Value` APIs.
3. Add thorough unit tests covering:
   - Round-trip of `MethodCall`, `MethodReturn`, `Error`, `Signal`, `unknown_member`, `PropertiesChanged` (`a{sv}` + `as` empty array), `Struct` inside `Variant` (like logind `Seat` `(so)`), `UnixFd`, `Double`, `Int64`/`Uint64`.
   - Big-endian (`b'B'`) message decoding.
   - Alignment padding verification (1/2/4/8-byte alignment, empty array of 8-byte-aligned struct `a(tu)`).
   - Malformed inputs: truncated buffer (`Incomplete`), `serial == 0`, invalid endian, invalid boolean `2`, invalid UTF-8, missing NUL, interior NUL, signature > 255 bytes, duplicate header field, wrong header field variant type, trailing body bytes, empty struct `()`, excessive nesting depth.

### Tests

- `cargo fmt -- --check`
- `cargo test --bin tema dbus_wire::`

### Done when

- All `dbus_wire::` tests pass with 0 warnings.

### Commit

`Add zero-dependency D-Bus wire encoder and decoder (dbus_wire)`

---

## Phase 2: Migrate `src/dbus.rs` to `dbus_wire` and remove `dbus-message-parser`

- **Goal:** Migrate `src/dbus.rs` and all of its unit tests from `dbus-message-parser` to `crate::dbus_wire`, remove `dbus-message-parser` from `Cargo.toml` and `Cargo.lock`, and verify every `tema` D-Bus test passes with 0 warnings.
- **Edit:**
  - `Cargo.toml`
  - `Cargo.lock`
  - `src/dbus.rs`

### Steps

1. Replace `dbus_message_parser` imports/types in `src/dbus.rs` with `crate::dbus_wire`:
   - Collapse `Decoding(#[from] DecodeError)` + `Encoding(#[from] EncodeError)` into a single `Wire(#[from] WireError)` variant in both `InitializationError` and `DbusError` (preventing duplicate `From<WireError>` impls).
   - Update `Value::UnixFD(_)` → `Value::UnixFd(_)`.
   - Update `handle_properties_changed`: `Array(changed_properties)` → `Array { items: changed_properties, .. }` and `DictEntry(entry)` → `DictEntry(k, v)`.
   - Update `read_sync`: `Message::decode(&buffer[..total])?` (no `buffer.clone().into()`).
   - Update `DbusReader`: replace `Message::decode_with_fds(msg.to_vec().into(), &raw_fds)` with `Message::decode(msg)` and guard `if let Some(nfds) = msg.unix_fds() { if (nfds as usize) > self.fds.len() { /* fatal decode error */ } ... }` before `self.fds.drain(0..nfds as usize)`.
   - Update tests in `src/dbus.rs`: `active_changed` uses `Value::dict_sv` & `Value::string_array`; reply/error helpers use `Message::method_return(serial, None)` / `Message::error(serial, name, None)` (no `.try_into().unwrap()` wrappers!).
2. Remove `dbus-message-parser = "4"` from root `Cargo.toml` and update `Cargo.lock` (confirming `bytes 1.1.0` is gone from `Cargo.lock`).
3. Run full formatting, `tema` D-Bus tests, `tema-ipc` & `tema-shell` tests, and `cargo build --workspace --bins`.

### Tests

- `cargo fmt -- --check`
- `cargo test --bin tema dbus`
- `cargo test -p tema-ipc`
- `cargo test -p tema-shell`
- `cargo build --workspace --bins`

### Done when

- All tests and workspace binary builds pass with 0 warnings, and `dbus-message-parser` is gone from `Cargo.lock`.

### Commit

`Migrate tema src/dbus.rs to crate::dbus_wire and drop dbus-message-parser`
