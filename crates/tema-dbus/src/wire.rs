//! Zero-dependency D-Bus wire protocol v1 encoder and decoder.

pub const FLAG_NO_REPLY_EXPECTED: u8 = 0x01;
pub const FLAG_ALLOW_INTERACTIVE_AUTHORIZATION: u8 = 0x04;
pub const MAX_MESSAGE_SIZE: usize = 128 * 1024 * 1024;
pub const MAX_ARRAY_SIZE: usize = 64 * 1024 * 1024;
pub const MAX_SIGNATURE_LEN: usize = 255;
pub const MAX_NESTING_DEPTH: usize = 64;

const HEADER_LEN: usize = 16;
const PROTOCOL_VERSION: u8 = 1;

const FIELD_PATH: u8 = 1;
const FIELD_INTERFACE: u8 = 2;
const FIELD_MEMBER: u8 = 3;
const FIELD_ERROR_NAME: u8 = 4;
const FIELD_REPLY_SERIAL: u8 = 5;
const FIELD_DESTINATION: u8 = 6;
const FIELD_SENDER: u8 = 7;
const FIELD_SIGNATURE: u8 = 8;
const FIELD_UNIX_FDS: u8 = 9;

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

impl MessageType {
    fn from_u8(byte: u8) -> Result<Self, WireError> {
        match byte {
            1 => Ok(Self::MethodCall),
            2 => Ok(Self::MethodReturn),
            3 => Ok(Self::Error),
            4 => Ok(Self::Signal),
            other => Err(WireError::InvalidMessageType(other)),
        }
    }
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
    Array {
        elem_sig: String,
        items: Vec<Value>,
    },
    Struct(Vec<Value>),
    DictEntry(Box<Value>, Box<Value>),
    Variant(Box<Value>),
    /// Compact representation of a D-Bus `ay` byte array.
    Bytes(Vec<u8>),
}

impl Value {
    /// Builds a D-Bus `as` (`Array` of `String`) value.
    pub fn string_array(items: Vec<String>) -> Value {
        Value::Array {
            elem_sig: "s".to_string(),
            items: items.into_iter().map(Value::String).collect(),
        }
    }

    /// Builds a D-Bus `a{sv}` (`Array` of `DictEntry(String, Variant)`) value.
    pub fn dict_sv(entries: Vec<(String, Value)>) -> Value {
        Value::Array {
            elem_sig: "{sv}".to_string(),
            items: entries
                .into_iter()
                .map(|(k, v)| {
                    Value::DictEntry(
                        Box::new(Value::String(k)),
                        Box::new(Value::Variant(Box::new(v))),
                    )
                })
                .collect(),
        }
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Self::Boolean(value)
    }
}

impl From<u8> for Value {
    fn from(value: u8) -> Self {
        Self::Byte(value)
    }
}

impl From<u32> for Value {
    fn from(value: u32) -> Self {
        Self::Uint32(value)
    }
}

impl From<i32> for Value {
    fn from(value: i32) -> Self {
        Self::Int32(value)
    }
}

impl From<u64> for Value {
    fn from(value: u64) -> Self {
        Self::Uint64(value)
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::String(value.to_string())
    }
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

impl Message {
    /// Creates a new `METHOD_CALL` message with `serial = 1` and `flags = 0`.
    pub fn method_call(
        destination: impl Into<String>,
        path: impl Into<String>,
        interface: impl Into<String>,
        member: impl Into<String>,
    ) -> Self {
        Self {
            kind: MessageType::MethodCall,
            flags: 0,
            serial: 1,
            path: Some(path.into()),
            interface: Some(interface.into()),
            member: Some(member.into()),
            error_name: None,
            reply_serial: None,
            destination: Some(destination.into()),
            sender: None,
            unix_fds: None,
            body: Vec::new(),
        }
    }

    /// Creates an `org.freedesktop.DBus.Properties.Get` method call for `property` on `interface`.
    pub fn property_get(
        destination: impl Into<String>,
        path: impl Into<String>,
        interface: impl Into<String>,
        property: impl Into<String>,
    ) -> Self {
        Self::method_call(destination, path, "org.freedesktop.DBus.Properties", "Get")
            .arg(interface.into())
            .arg(property.into())
    }

    /// Creates a new `SIGNAL` message with `serial = 1` and `flags = FLAG_NO_REPLY_EXPECTED`.
    pub fn signal(
        path: impl Into<String>,
        interface: impl Into<String>,
        member: impl Into<String>,
    ) -> Self {
        Self {
            kind: MessageType::Signal,
            flags: FLAG_NO_REPLY_EXPECTED,
            serial: 1,
            path: Some(path.into()),
            interface: Some(interface.into()),
            member: Some(member.into()),
            error_name: None,
            reply_serial: None,
            destination: None,
            sender: None,
            unix_fds: None,
            body: Vec::new(),
        }
    }

    /// Creates a new `METHOD_RETURN` message with `serial = 1` and `flags = FLAG_NO_REPLY_EXPECTED`.
    pub fn method_return(reply_serial: u32, destination: Option<String>) -> Self {
        Self {
            kind: MessageType::MethodReturn,
            flags: FLAG_NO_REPLY_EXPECTED,
            serial: 1,
            path: None,
            interface: None,
            member: None,
            error_name: None,
            reply_serial: Some(reply_serial),
            destination,
            sender: None,
            unix_fds: None,
            body: Vec::new(),
        }
    }

    /// Creates a new `ERROR` message with `serial = 1` and `flags = FLAG_NO_REPLY_EXPECTED`.
    pub fn error(
        reply_serial: u32,
        error_name: impl Into<String>,
        destination: Option<String>,
    ) -> Self {
        Self {
            kind: MessageType::Error,
            flags: FLAG_NO_REPLY_EXPECTED,
            serial: 1,
            path: None,
            interface: None,
            member: None,
            error_name: Some(error_name.into()),
            reply_serial: Some(reply_serial),
            destination,
            sender: None,
            unix_fds: None,
            body: Vec::new(),
        }
    }

    /// Builds an `org.freedesktop.DBus.Error.UnknownMember` reply if this message specifies a member.
    pub fn unknown_member(&self) -> Option<Message> {
        let member = self.member.as_deref()?;
        Some(
            Message::error(
                self.serial,
                "org.freedesktop.DBus.Error.UnknownMember",
                self.sender.clone(),
            )
            .arg(format!("does not have a member {member}")),
        )
    }

    pub fn with_flags(mut self, flags: u8) -> Self {
        self.flags = flags;
        self
    }

    pub fn allow_interactive_auth(mut self) -> Self {
        self.flags |= FLAG_ALLOW_INTERACTIVE_AUTHORIZATION;
        self
    }

    pub fn with_serial(mut self, serial: u32) -> Self {
        self.serial = serial;
        self
    }

    pub fn set_serial(&mut self, serial: u32) {
        self.serial = serial;
    }

    pub fn with_sender(mut self, sender: impl Into<String>) -> Self {
        self.sender = Some(sender.into());
        self
    }

    pub fn with_unix_fds(mut self, count: u32) -> Self {
        self.unix_fds = Some(count);
        self
    }

    pub fn add_value(&mut self, value: Value) {
        self.body.push(value);
    }

    pub fn arg(mut self, value: impl Into<Value>) -> Self {
        self.body.push(value.into());
        self
    }

    pub fn body(&self) -> &[Value] {
        &self.body
    }

    pub fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }

    pub fn interface(&self) -> Option<&str> {
        self.interface.as_deref()
    }

    pub fn member(&self) -> Option<&str> {
        self.member.as_deref()
    }

    pub fn error_name(&self) -> Option<&str> {
        self.error_name.as_deref()
    }

    pub fn sender(&self) -> Option<&str> {
        self.sender.as_deref()
    }

    pub fn destination(&self) -> Option<&str> {
        self.destination.as_deref()
    }

    pub fn reply_serial(&self) -> Option<u32> {
        self.reply_serial
    }

    pub fn unix_fds(&self) -> Option<u32> {
        self.unix_fds
    }

    pub fn serial(&self) -> u32 {
        self.serial
    }

    /// Encodes the message into D-Bus v1 little-endian wire format.
    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        if self.serial == 0 {
            return Err(WireError::InvalidHeader("zero serial"));
        }
        if self.reply_serial == Some(0) {
            return Err(WireError::InvalidHeader("zero reply serial"));
        }

        if let Some(path) = &self.path {
            validate_object_path(path)?;
        }
        if let Some(interface) = &self.interface {
            validate_interface(interface)?;
        }
        if let Some(member) = &self.member {
            validate_member(member)?;
        }
        if let Some(error_name) = &self.error_name {
            validate_interface(error_name)?;
        }
        if let Some(destination) = &self.destination {
            validate_no_nul(destination)?;
        }
        if let Some(sender) = &self.sender {
            validate_no_nul(sender)?;
        }

        let mut body_sig = String::new();
        for val in &self.body {
            write_value_sig(val, &mut body_sig, false, 0)?;
            if body_sig.len() > MAX_SIGNATURE_LEN {
                return Err(WireError::InvalidSignature("signature exceeds 255 bytes".into()));
            }
        }

        let mut body_buf = Vec::new();
        for val in &self.body {
            encode_value(&mut body_buf, val)?;
        }

        let mut out = Vec::with_capacity(64 + body_buf.len());
        out.push(b'l');
        out.push(self.kind as u8);
        out.push(self.flags);
        out.push(PROTOCOL_VERSION);
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&self.serial.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());

        if let Some(path) = &self.path {
            write_header_field(&mut out, FIELD_PATH, "o", |buf| write_string_with_u32(buf, path))?;
        }
        if let Some(interface) = &self.interface {
            write_header_field(&mut out, FIELD_INTERFACE, "s", |buf| {
                write_string_with_u32(buf, interface)
            })?;
        }
        if let Some(member) = &self.member {
            write_header_field(&mut out, FIELD_MEMBER, "s", |buf| {
                write_string_with_u32(buf, member)
            })?;
        }
        if let Some(error_name) = &self.error_name {
            write_header_field(&mut out, FIELD_ERROR_NAME, "s", |buf| {
                write_string_with_u32(buf, error_name)
            })?;
        }
        if let Some(reply_serial) = self.reply_serial {
            write_header_field(&mut out, FIELD_REPLY_SERIAL, "u", |buf| {
                align_buf(buf, 4);
                buf.extend_from_slice(&reply_serial.to_le_bytes());
                Ok(())
            })?;
        }
        if let Some(destination) = &self.destination {
            write_header_field(&mut out, FIELD_DESTINATION, "s", |buf| {
                write_string_with_u32(buf, destination)
            })?;
        }
        if let Some(sender) = &self.sender {
            write_header_field(&mut out, FIELD_SENDER, "s", |buf| {
                write_string_with_u32(buf, sender)
            })?;
        }
        if !body_sig.is_empty() {
            write_header_field(&mut out, FIELD_SIGNATURE, "g", |buf| {
                write_signature_bytes(buf, &body_sig)
            })?;
        }
        if let Some(unix_fds) = self.unix_fds {
            write_header_field(&mut out, FIELD_UNIX_FDS, "u", |buf| {
                align_buf(buf, 4);
                buf.extend_from_slice(&unix_fds.to_le_bytes());
                Ok(())
            })?;
        }

        let fields_len = out.len() - HEADER_LEN;
        if fields_len > MAX_ARRAY_SIZE {
            return Err(WireError::MessageTooLarge);
        }

        align_buf(&mut out, 8);
        let body_len = body_buf.len();
        let total = out
            .len()
            .checked_add(body_len)
            .ok_or(WireError::MessageTooLarge)?;
        if total > MAX_MESSAGE_SIZE {
            return Err(WireError::MessageTooLarge);
        }

        let body_len_u32 = u32::try_from(body_len).map_err(|_| WireError::MessageTooLarge)?;
        let fields_len_u32 = u32::try_from(fields_len).map_err(|_| WireError::MessageTooLarge)?;
        out[4..8].copy_from_slice(&body_len_u32.to_le_bytes());
        out[12..16].copy_from_slice(&fields_len_u32.to_le_bytes());
        out.extend_from_slice(&body_buf);
        Ok(out)
    }

    /// Inspects a buffered byte slice and returns `Ok(Some(total_len))` once
    /// at least the 16-byte D-Bus header is present and valid, or `Ok(None)`
    /// if fewer than 16 bytes are buffered. Rejects invalid endianness,
    /// invalid message type, unsupported version, oversized header fields
    /// (`> MAX_ARRAY_SIZE`), or total sizes exceeding `MAX_MESSAGE_SIZE`.
    pub fn peek_frame_len(buf: &[u8]) -> Result<Option<usize>, WireError> {
        if buf.len() < HEADER_LEN {
            return Ok(None);
        }

        let endian = match buf[0] {
            b'l' => Endian::Little,
            b'B' => Endian::Big,
            other => return Err(WireError::InvalidEndian(other)),
        };
        MessageType::from_u8(buf[1])?;
        if buf[3] != PROTOCOL_VERSION {
            return Err(WireError::UnsupportedVersion(buf[3]));
        }

        let body_len = endian.u32(&buf[4..8]);
        let fields_len = endian.u32(&buf[12..16]) as usize;
        if fields_len > MAX_ARRAY_SIZE {
            return Err(WireError::MessageTooLarge);
        }
        let aligned_fields = align_up(fields_len, 8).ok_or(WireError::MessageTooLarge)?;
        let total = HEADER_LEN
            .checked_add(aligned_fields)
            .and_then(|n| n.checked_add(body_len as usize));
        let Some(total) = total.filter(|&n| n <= MAX_MESSAGE_SIZE) else {
            return Err(WireError::MessageTooLarge);
        };
        Ok(Some(total))
    }

    /// Decodes a single D-Bus v1 message from `bytes`, returning the message and bytes consumed.
    pub fn decode(bytes: &[u8]) -> Result<(Message, usize), WireError> {
        if bytes.len() < HEADER_LEN {
            return Err(WireError::Incomplete { needed: HEADER_LEN, have: bytes.len() });
        }

        let endian = match bytes[0] {
            b'l' => Endian::Little,
            b'B' => Endian::Big,
            other => return Err(WireError::InvalidEndian(other)),
        };
        let kind = MessageType::from_u8(bytes[1])?;
        let flags = bytes[2];
        let version = bytes[3];
        if version != PROTOCOL_VERSION {
            return Err(WireError::UnsupportedVersion(version));
        }

        let body_len = endian.u32(&bytes[4..8]);
        let serial = endian.u32(&bytes[8..12]);
        if serial == 0 {
            return Err(WireError::InvalidHeader("zero serial"));
        }
        let fields_len = endian.u32(&bytes[12..16]);

        let fields_len_usize = fields_len as usize;
        if fields_len_usize > MAX_ARRAY_SIZE {
            return Err(WireError::MessageTooLarge);
        }
        let padded_fields = align_up(fields_len_usize, 8).ok_or(WireError::MessageTooLarge)?;
        let total = HEADER_LEN
            .checked_add(padded_fields)
            .and_then(|v| v.checked_add(body_len as usize))
            .ok_or(WireError::MessageTooLarge)?;
        if total > MAX_MESSAGE_SIZE {
            return Err(WireError::MessageTooLarge);
        }
        if bytes.len() < total {
            return Err(WireError::Incomplete { needed: total, have: bytes.len() });
        }

        let fields_end = HEADER_LEN + fields_len_usize;
        let body_start = HEADER_LEN + padded_fields;
        let mut reader = Reader { bytes, endian, cursor: HEADER_LEN };

        let mut msg = Message {
            kind,
            flags,
            serial,
            path: None,
            interface: None,
            member: None,
            error_name: None,
            reply_serial: None,
            destination: None,
            sender: None,
            unix_fds: None,
            body: Vec::new(),
        };
        let mut body_signature: Option<String> = None;
        let mut seen_fields = [false; 256];

        while reader.cursor < fields_end {
            reader.align(8, fields_end)?;
            let code = reader.read_u8(fields_end)?;
            if code == 0 {
                return Err(WireError::InvalidHeader("invalid header field code 0"));
            }
            if seen_fields[code as usize] {
                return Err(WireError::InvalidHeader("duplicate header field"));
            }
            seen_fields[code as usize] = true;

            let sig_str = reader.read_sig_str(fields_end)?;
            let field_sig = parse_single_type_at(sig_str, false, 3)?;
            let value = reader.decode_sig(&field_sig, fields_end, 3)?;

            match code {
                FIELD_PATH => match value {
                    Value::ObjectPath(p) => msg.path = Some(p),
                    _ => return Err(WireError::InvalidHeader("invalid header field type")),
                },
                FIELD_INTERFACE => match value {
                    Value::String(s) => msg.interface = Some(s),
                    _ => return Err(WireError::InvalidHeader("invalid header field type")),
                },
                FIELD_MEMBER => match value {
                    Value::String(s) => msg.member = Some(s),
                    _ => return Err(WireError::InvalidHeader("invalid header field type")),
                },
                FIELD_ERROR_NAME => match value {
                    Value::String(s) => msg.error_name = Some(s),
                    _ => return Err(WireError::InvalidHeader("invalid header field type")),
                },
                FIELD_REPLY_SERIAL => match value {
                    Value::Uint32(0) => return Err(WireError::InvalidHeader("zero reply serial")),
                    Value::Uint32(u) => msg.reply_serial = Some(u),
                    _ => return Err(WireError::InvalidHeader("invalid header field type")),
                },
                FIELD_DESTINATION => match value {
                    Value::String(s) => msg.destination = Some(s),
                    _ => return Err(WireError::InvalidHeader("invalid header field type")),
                },
                FIELD_SENDER => match value {
                    Value::String(s) => msg.sender = Some(s),
                    _ => return Err(WireError::InvalidHeader("invalid header field type")),
                },
                FIELD_SIGNATURE => match value {
                    Value::Signature(g) => body_signature = Some(g),
                    _ => return Err(WireError::InvalidHeader("invalid header field type")),
                },
                FIELD_UNIX_FDS => match value {
                    Value::Uint32(u) => msg.unix_fds = Some(u),
                    _ => return Err(WireError::InvalidHeader("invalid header field type")),
                },
                _ => {}
            }
        }

        reader.cursor = body_start;
        match body_signature {
            None => {
                if body_len != 0 {
                    return Err(WireError::InvalidHeader("body present without signature"));
                }
            }
            Some(sig) => {
                let types = parse_signature(&sig)?;
                for ty in &types {
                    msg.body.push(reader.decode_sig(ty, total, 0)?);
                }
                if reader.cursor != total {
                    return Err(WireError::InvalidHeader("trailing bytes in message body"));
                }
            }
        }

        Ok((msg, total))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SigType {
    Byte,
    Boolean,
    Int16,
    Uint16,
    Int32,
    Uint32,
    Int64,
    Uint64,
    Double,
    String,
    ObjectPath,
    Signature,
    UnixFd,
    Array(Box<SigType>),
    Struct(Vec<SigType>),
    DictEntry(Box<SigType>, Box<SigType>),
    Variant,
}

impl SigType {
    fn alignment(&self) -> usize {
        match self {
            Self::Byte | Self::Signature | Self::Variant => 1,
            Self::Int16 | Self::Uint16 => 2,
            Self::Boolean
            | Self::Int32
            | Self::Uint32
            | Self::String
            | Self::ObjectPath
            | Self::UnixFd
            | Self::Array(_) => 4,
            Self::Int64 | Self::Uint64 | Self::Double | Self::Struct(_) | Self::DictEntry(_, _) => {
                8
            }
        }
    }

    fn is_basic(&self) -> bool {
        matches!(
            self,
            Self::Byte
                | Self::Boolean
                | Self::Int16
                | Self::Uint16
                | Self::Int32
                | Self::Uint32
                | Self::Int64
                | Self::Uint64
                | Self::Double
                | Self::String
                | Self::ObjectPath
                | Self::Signature
                | Self::UnixFd
        )
    }

    fn write_sig(&self, out: &mut String) {
        match self {
            Self::Byte => out.push('y'),
            Self::Boolean => out.push('b'),
            Self::Int16 => out.push('n'),
            Self::Uint16 => out.push('q'),
            Self::Int32 => out.push('i'),
            Self::Uint32 => out.push('u'),
            Self::Int64 => out.push('x'),
            Self::Uint64 => out.push('t'),
            Self::Double => out.push('d'),
            Self::String => out.push('s'),
            Self::ObjectPath => out.push('o'),
            Self::Signature => out.push('g'),
            Self::UnixFd => out.push('h'),
            Self::Array(elem) => {
                out.push('a');
                elem.write_sig(out);
            }
            Self::Struct(fields) => {
                out.push('(');
                for f in fields {
                    f.write_sig(out);
                }
                out.push(')');
            }
            Self::DictEntry(k, v) => {
                out.push('{');
                k.write_sig(out);
                v.write_sig(out);
                out.push('}');
            }
            Self::Variant => out.push('v'),
        }
    }

    fn to_sig(&self) -> String {
        let mut s = String::new();
        self.write_sig(&mut s);
        s
    }
}

fn check_sig_common(sig: &str) -> Result<(), WireError> {
    if sig.len() > MAX_SIGNATURE_LEN {
        return Err(WireError::InvalidSignature("signature exceeds 255 bytes".into()));
    }
    if sig.as_bytes().contains(&0) {
        return Err(WireError::InteriorNul);
    }
    Ok(())
}

fn parse_signature(sig: &str) -> Result<Vec<SigType>, WireError> {
    check_sig_common(sig)?;
    let bytes = sig.as_bytes();
    let mut pos = 0;
    let mut types = Vec::new();
    while pos < bytes.len() {
        types.push(parse_one_sig(bytes, &mut pos, false, 0)?);
    }
    Ok(types)
}

fn parse_single_type_at(
    sig: &str,
    allow_dict_entry: bool,
    depth: usize,
) -> Result<SigType, WireError> {
    check_sig_common(sig)?;
    let bytes = sig.as_bytes();
    let mut pos = 0;
    let ty = parse_one_sig(bytes, &mut pos, allow_dict_entry, depth)?;
    if pos != bytes.len() {
        return Err(WireError::InvalidSignature(format!(
            "expected single complete type, got '{sig}'"
        )));
    }
    Ok(ty)
}

fn parse_one_sig(
    bytes: &[u8],
    pos: &mut usize,
    allow_dict_entry: bool,
    depth: usize,
) -> Result<SigType, WireError> {
    let &b = bytes
        .get(*pos)
        .ok_or_else(|| WireError::InvalidSignature("unexpected end of signature".into()))?;
    *pos += 1;
    match b {
        b'y' => Ok(SigType::Byte),
        b'b' => Ok(SigType::Boolean),
        b'n' => Ok(SigType::Int16),
        b'q' => Ok(SigType::Uint16),
        b'i' => Ok(SigType::Int32),
        b'u' => Ok(SigType::Uint32),
        b'x' => Ok(SigType::Int64),
        b't' => Ok(SigType::Uint64),
        b'd' => Ok(SigType::Double),
        b's' => Ok(SigType::String),
        b'o' => Ok(SigType::ObjectPath),
        b'g' => Ok(SigType::Signature),
        b'h' => Ok(SigType::UnixFd),
        b'v' => Ok(SigType::Variant),
        b'a' => {
            if depth + 1 > MAX_NESTING_DEPTH {
                return Err(WireError::NestingTooDeep);
            }
            let elem = parse_one_sig(bytes, pos, true, depth + 1)?;
            Ok(SigType::Array(Box::new(elem)))
        }
        b'(' => {
            if depth + 1 > MAX_NESTING_DEPTH {
                return Err(WireError::NestingTooDeep);
            }
            let mut fields = Vec::new();
            while bytes.get(*pos) != Some(&b')') {
                if *pos >= bytes.len() {
                    return Err(WireError::InvalidSignature("unclosed struct".into()));
                }
                fields.push(parse_one_sig(bytes, pos, false, depth + 1)?);
            }
            *pos += 1;
            if fields.is_empty() {
                return Err(WireError::InvalidSignature("empty struct".into()));
            }
            Ok(SigType::Struct(fields))
        }
        b'{' => {
            if !allow_dict_entry {
                return Err(WireError::InvalidSignature(
                    "dict entry only valid as array element".into(),
                ));
            }
            if depth + 1 > MAX_NESTING_DEPTH {
                return Err(WireError::NestingTooDeep);
            }
            let key = parse_one_sig(bytes, pos, false, depth + 1)?;
            if !key.is_basic() {
                return Err(WireError::InvalidSignature(
                    "dict entry key must be basic type".into(),
                ));
            }
            let val = parse_one_sig(bytes, pos, false, depth + 1)?;
            if bytes.get(*pos) != Some(&b'}') {
                return Err(WireError::InvalidSignature("dict entry must have two fields".into()));
            }
            *pos += 1;
            Ok(SigType::DictEntry(Box::new(key), Box::new(val)))
        }
        other => Err(WireError::InvalidSignature(format!(
            "invalid signature byte '{}'",
            char::from(other)
        ))),
    }
}

fn validate_no_nul(s: &str) -> Result<(), WireError> {
    if s.as_bytes().contains(&0) {
        return Err(WireError::InteriorNul);
    }
    Ok(())
}

fn validate_object_path(path: &str) -> Result<(), WireError> {
    validate_no_nul(path)?;
    if path == "/" {
        return Ok(());
    }
    if !path.starts_with('/')
        || path.ends_with('/')
        || path.contains("//")
        || !path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'/')
    {
        return Err(WireError::InvalidHeader("invalid object path"));
    }
    Ok(())
}

fn is_ident_segment(seg: &str) -> bool {
    let mut bytes = seg.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn validate_interface(name: &str) -> Result<(), WireError> {
    validate_no_nul(name)?;
    if !name.contains('.') || !name.split('.').all(is_ident_segment) {
        return Err(WireError::InvalidHeader("invalid interface or error name"));
    }
    Ok(())
}

fn validate_member(name: &str) -> Result<(), WireError> {
    validate_no_nul(name)?;
    if !is_ident_segment(name) {
        return Err(WireError::InvalidHeader("invalid member name"));
    }
    Ok(())
}

fn validate_value_against_sig(val: &Value, sig: &SigType, depth: usize) -> Result<(), WireError> {
    if depth > MAX_NESTING_DEPTH {
        return Err(WireError::NestingTooDeep);
    }
    match (val, sig) {
        (Value::Byte(_), SigType::Byte)
        | (Value::Boolean(_), SigType::Boolean)
        | (Value::Int16(_), SigType::Int16)
        | (Value::Uint16(_), SigType::Uint16)
        | (Value::Int32(_), SigType::Int32)
        | (Value::Uint32(_), SigType::Uint32)
        | (Value::Int64(_), SigType::Int64)
        | (Value::Uint64(_), SigType::Uint64)
        | (Value::Double(_), SigType::Double)
        | (Value::UnixFd(_), SigType::UnixFd) => Ok(()),
        (Value::String(s), SigType::String) => validate_no_nul(s),
        (Value::ObjectPath(p), SigType::ObjectPath) => validate_object_path(p),
        (Value::Signature(g), SigType::Signature) => parse_signature(g).map(|_| ()),
        (Value::Bytes(_), SigType::Array(expected_elem))
            if matches!(expected_elem.as_ref(), SigType::Byte) =>
        {
            if depth + 1 > MAX_NESTING_DEPTH {
                return Err(WireError::NestingTooDeep);
            }
            Ok(())
        }
        (Value::Array { elem_sig, items }, SigType::Array(expected_elem)) => {
            if depth + 1 > MAX_NESTING_DEPTH {
                return Err(WireError::NestingTooDeep);
            }
            let actual = parse_single_type_at(elem_sig, true, depth + 1)?;
            if &actual != expected_elem.as_ref() {
                return Err(WireError::InvalidSignature(format!(
                    "array element signature mismatch: expected '{}', got '{elem_sig}'",
                    expected_elem.to_sig()
                )));
            }
            for item in items {
                validate_value_against_sig(item, &actual, depth + 1)?;
            }
            Ok(())
        }
        (Value::Struct(fields), SigType::Struct(expected_fields)) => {
            if depth + 1 > MAX_NESTING_DEPTH {
                return Err(WireError::NestingTooDeep);
            }
            if fields.len() != expected_fields.len() {
                return Err(WireError::InvalidSignature("struct field count mismatch".into()));
            }
            for (f, ef) in fields.iter().zip(expected_fields) {
                validate_value_against_sig(f, ef, depth + 1)?;
            }
            Ok(())
        }
        (Value::DictEntry(k, v), SigType::DictEntry(ek, ev)) => {
            if depth + 1 > MAX_NESTING_DEPTH {
                return Err(WireError::NestingTooDeep);
            }
            validate_value_against_sig(k, ek, depth + 1)?;
            validate_value_against_sig(v, ev, depth + 1)?;
            Ok(())
        }
        (Value::Variant(inner), SigType::Variant) => {
            if depth + 1 > MAX_NESTING_DEPTH {
                return Err(WireError::NestingTooDeep);
            }
            let mut inner_sig = String::new();
            write_value_sig(inner, &mut inner_sig, false, depth + 1)?;
            if inner_sig.len() > MAX_SIGNATURE_LEN {
                return Err(WireError::InvalidSignature("signature exceeds 255 bytes".into()));
            }
            Ok(())
        }
        _ => Err(WireError::InvalidSignature(format!(
            "value does not match expected signature '{}'",
            sig.to_sig()
        ))),
    }
}

fn write_value_sig(
    val: &Value,
    out: &mut String,
    allow_dict_entry: bool,
    depth: usize,
) -> Result<(), WireError> {
    match val {
        Value::Byte(_) => out.push('y'),
        Value::Boolean(_) => out.push('b'),
        Value::Int16(_) => out.push('n'),
        Value::Uint16(_) => out.push('q'),
        Value::Int32(_) => out.push('i'),
        Value::Uint32(_) => out.push('u'),
        Value::Int64(_) => out.push('x'),
        Value::Uint64(_) => out.push('t'),
        Value::Double(_) => out.push('d'),
        Value::String(s) => {
            validate_no_nul(s)?;
            out.push('s');
        }
        Value::ObjectPath(p) => {
            validate_object_path(p)?;
            out.push('o');
        }
        Value::Signature(g) => {
            parse_signature(g)?;
            out.push('g');
        }
        Value::UnixFd(_) => out.push('h'),
        Value::Bytes(_) => {
            if depth + 1 > MAX_NESTING_DEPTH {
                return Err(WireError::NestingTooDeep);
            }
            out.push_str("ay");
        }
        Value::Array { elem_sig, items } => {
            if depth + 1 > MAX_NESTING_DEPTH {
                return Err(WireError::NestingTooDeep);
            }
            let expected = parse_single_type_at(elem_sig, true, depth + 1)?;
            for item in items {
                validate_value_against_sig(item, &expected, depth + 1)?;
            }
            out.push('a');
            out.push_str(elem_sig);
        }
        Value::Struct(fields) => {
            if depth + 1 > MAX_NESTING_DEPTH {
                return Err(WireError::NestingTooDeep);
            }
            if fields.is_empty() {
                return Err(WireError::InvalidSignature("empty struct".into()));
            }
            out.push('(');
            for f in fields {
                write_value_sig(f, out, false, depth + 1)?;
            }
            out.push(')');
        }
        Value::DictEntry(k, v) => {
            if !allow_dict_entry {
                return Err(WireError::InvalidSignature(
                    "dict entry only valid as array element".into(),
                ));
            }
            if depth + 1 > MAX_NESTING_DEPTH {
                return Err(WireError::NestingTooDeep);
            }
            let mut k_sig = String::new();
            write_value_sig(k, &mut k_sig, false, depth + 1)?;
            let k_ty = parse_single_type_at(&k_sig, false, depth + 1)?;
            if !k_ty.is_basic() {
                return Err(WireError::InvalidSignature(
                    "dict entry key must be basic type".into(),
                ));
            }
            out.push('{');
            out.push_str(&k_sig);
            write_value_sig(v, out, false, depth + 1)?;
            out.push('}');
        }
        Value::Variant(inner) => {
            if depth + 1 > MAX_NESTING_DEPTH {
                return Err(WireError::NestingTooDeep);
            }
            let mut inner_sig = String::new();
            write_value_sig(inner, &mut inner_sig, false, depth + 1)?;
            if inner_sig.len() > MAX_SIGNATURE_LEN {
                return Err(WireError::InvalidSignature("signature exceeds 255 bytes".into()));
            }
            out.push('v');
        }
    }
    if out.len() > MAX_SIGNATURE_LEN {
        return Err(WireError::InvalidSignature("signature exceeds 255 bytes".into()));
    }
    Ok(())
}

fn align_up(offset: usize, align: usize) -> Option<usize> {
    let mask = align - 1;
    offset.checked_add(mask).map(|v| v & !mask)
}

fn align_buf(buf: &mut Vec<u8>, align: usize) {
    let rem = buf.len() & (align - 1);
    if rem != 0 {
        buf.resize(buf.len() + (align - rem), 0);
    }
}

fn write_string_with_u32(buf: &mut Vec<u8>, s: &str) -> Result<(), WireError> {
    align_buf(buf, 4);
    let len = u32::try_from(s.len()).map_err(|_| WireError::MessageTooLarge)?;
    if s.len() > MAX_ARRAY_SIZE {
        return Err(WireError::MessageTooLarge);
    }
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
    buf.push(0);
    Ok(())
}

fn write_signature_bytes(buf: &mut Vec<u8>, sig: &str) -> Result<(), WireError> {
    let len = u8::try_from(sig.len())
        .map_err(|_| WireError::InvalidSignature("signature exceeds 255 bytes".into()))?;
    buf.push(len);
    buf.extend_from_slice(sig.as_bytes());
    buf.push(0);
    Ok(())
}

fn write_header_field(
    buf: &mut Vec<u8>,
    code: u8,
    sig: &str,
    write_val: impl FnOnce(&mut Vec<u8>) -> Result<(), WireError>,
) -> Result<(), WireError> {
    align_buf(buf, 8);
    buf.push(code);
    write_signature_bytes(buf, sig)?;
    write_val(buf)
}

fn encode_value(buf: &mut Vec<u8>, val: &Value) -> Result<(), WireError> {
    match val {
        Value::Byte(v) => buf.push(*v),
        Value::Boolean(v) => {
            align_buf(buf, 4);
            buf.extend_from_slice(&u32::from(*v).to_le_bytes());
        }
        Value::Int16(v) => {
            align_buf(buf, 2);
            buf.extend_from_slice(&v.to_le_bytes());
        }
        Value::Uint16(v) => {
            align_buf(buf, 2);
            buf.extend_from_slice(&v.to_le_bytes());
        }
        Value::Int32(v) => {
            align_buf(buf, 4);
            buf.extend_from_slice(&v.to_le_bytes());
        }
        Value::Uint32(v) | Value::UnixFd(v) => {
            align_buf(buf, 4);
            buf.extend_from_slice(&v.to_le_bytes());
        }
        Value::Int64(v) => {
            align_buf(buf, 8);
            buf.extend_from_slice(&v.to_le_bytes());
        }
        Value::Uint64(v) => {
            align_buf(buf, 8);
            buf.extend_from_slice(&v.to_le_bytes());
        }
        Value::Double(v) => {
            align_buf(buf, 8);
            buf.extend_from_slice(&v.to_le_bytes());
        }
        Value::String(s) | Value::ObjectPath(s) => write_string_with_u32(buf, s)?,
        Value::Signature(g) => write_signature_bytes(buf, g)?,
        Value::Bytes(bytes) => {
            align_buf(buf, 4);
            if bytes.len() > MAX_ARRAY_SIZE {
                return Err(WireError::MessageTooLarge);
            }
            let len_u32 = u32::try_from(bytes.len()).map_err(|_| WireError::MessageTooLarge)?;
            buf.extend_from_slice(&len_u32.to_le_bytes());
            buf.extend_from_slice(bytes);
        }
        Value::Array { elem_sig, items } => {
            let elem_ty = parse_single_type_at(elem_sig, true, 1)?;
            align_buf(buf, 4);
            let len_pos = buf.len();
            buf.extend_from_slice(&0u32.to_le_bytes());
            align_buf(buf, elem_ty.alignment());
            let data_start = buf.len();
            for item in items {
                encode_value(buf, item)?;
            }
            let byte_len = buf.len() - data_start;
            if byte_len > MAX_ARRAY_SIZE {
                return Err(WireError::MessageTooLarge);
            }
            let len_u32 = u32::try_from(byte_len).map_err(|_| WireError::MessageTooLarge)?;
            buf[len_pos..len_pos + 4].copy_from_slice(&len_u32.to_le_bytes());
        }
        Value::Struct(fields) => {
            align_buf(buf, 8);
            for f in fields {
                encode_value(buf, f)?;
            }
        }
        Value::DictEntry(k, v) => {
            align_buf(buf, 8);
            encode_value(buf, k)?;
            encode_value(buf, v)?;
        }
        Value::Variant(inner) => {
            let mut inner_sig = String::new();
            write_value_sig(inner, &mut inner_sig, false, 1)?;
            write_signature_bytes(buf, &inner_sig)?;
            encode_value(buf, inner)?;
        }
    }
    if buf.len() > MAX_MESSAGE_SIZE {
        return Err(WireError::MessageTooLarge);
    }
    Ok(())
}

#[derive(Copy, Clone)]
enum Endian {
    Little,
    Big,
}

impl Endian {
    fn u16(self, b: &[u8]) -> u16 {
        let arr: [u8; 2] = b.try_into().unwrap();
        match self {
            Self::Little => u16::from_le_bytes(arr),
            Self::Big => u16::from_be_bytes(arr),
        }
    }

    fn i16(self, b: &[u8]) -> i16 {
        let arr: [u8; 2] = b.try_into().unwrap();
        match self {
            Self::Little => i16::from_le_bytes(arr),
            Self::Big => i16::from_be_bytes(arr),
        }
    }

    fn u32(self, b: &[u8]) -> u32 {
        let arr: [u8; 4] = b.try_into().unwrap();
        match self {
            Self::Little => u32::from_le_bytes(arr),
            Self::Big => u32::from_be_bytes(arr),
        }
    }

    fn i32(self, b: &[u8]) -> i32 {
        let arr: [u8; 4] = b.try_into().unwrap();
        match self {
            Self::Little => i32::from_le_bytes(arr),
            Self::Big => i32::from_be_bytes(arr),
        }
    }

    fn u64(self, b: &[u8]) -> u64 {
        let arr: [u8; 8] = b.try_into().unwrap();
        match self {
            Self::Little => u64::from_le_bytes(arr),
            Self::Big => u64::from_be_bytes(arr),
        }
    }

    fn i64(self, b: &[u8]) -> i64 {
        let arr: [u8; 8] = b.try_into().unwrap();
        match self {
            Self::Little => i64::from_le_bytes(arr),
            Self::Big => i64::from_be_bytes(arr),
        }
    }

    fn f64(self, b: &[u8]) -> f64 {
        let arr: [u8; 8] = b.try_into().unwrap();
        match self {
            Self::Little => f64::from_le_bytes(arr),
            Self::Big => f64::from_be_bytes(arr),
        }
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    endian: Endian,
    cursor: usize,
}

impl<'a> Reader<'a> {
    fn align(&mut self, align: usize, limit: usize) -> Result<(), WireError> {
        let aligned = align_up(self.cursor, align).ok_or(WireError::MessageTooLarge)?;
        if aligned > limit {
            return Err(WireError::Incomplete { needed: aligned, have: limit });
        }
        self.cursor = aligned;
        Ok(())
    }

    fn take(&mut self, n: usize, limit: usize) -> Result<&'a [u8], WireError> {
        let end = self
            .cursor
            .checked_add(n)
            .ok_or(WireError::MessageTooLarge)?;
        if end > limit {
            return Err(WireError::Incomplete { needed: end, have: limit });
        }
        let slice = &self.bytes[self.cursor..end];
        self.cursor = end;
        Ok(slice)
    }

    fn read_u8(&mut self, limit: usize) -> Result<u8, WireError> {
        Ok(self.take(1, limit)?[0])
    }

    fn read_u16(&mut self, limit: usize) -> Result<u16, WireError> {
        self.align(2, limit)?;
        let b = self.take(2, limit)?;
        Ok(self.endian.u16(b))
    }

    fn read_i16(&mut self, limit: usize) -> Result<i16, WireError> {
        self.align(2, limit)?;
        let b = self.take(2, limit)?;
        Ok(self.endian.i16(b))
    }

    fn read_u32(&mut self, limit: usize) -> Result<u32, WireError> {
        self.align(4, limit)?;
        let b = self.take(4, limit)?;
        Ok(self.endian.u32(b))
    }

    fn read_i32(&mut self, limit: usize) -> Result<i32, WireError> {
        self.align(4, limit)?;
        let b = self.take(4, limit)?;
        Ok(self.endian.i32(b))
    }

    fn read_u64(&mut self, limit: usize) -> Result<u64, WireError> {
        self.align(8, limit)?;
        let b = self.take(8, limit)?;
        Ok(self.endian.u64(b))
    }

    fn read_i64(&mut self, limit: usize) -> Result<i64, WireError> {
        self.align(8, limit)?;
        let b = self.take(8, limit)?;
        Ok(self.endian.i64(b))
    }

    fn read_f64(&mut self, limit: usize) -> Result<f64, WireError> {
        self.align(8, limit)?;
        let b = self.take(8, limit)?;
        Ok(self.endian.f64(b))
    }

    fn read_nul_str(&mut self, len: usize, limit: usize) -> Result<&'a str, WireError> {
        let data = self.take(len, limit)?;
        let nul = self.read_u8(limit)?;
        if nul != 0 {
            return Err(WireError::MissingNul);
        }
        if data.contains(&0) {
            return Err(WireError::InteriorNul);
        }
        std::str::from_utf8(data).map_err(|_| WireError::InvalidUtf8)
    }

    fn read_u32_str(&mut self, limit: usize) -> Result<String, WireError> {
        let len = self.read_u32(limit)? as usize;
        if len > MAX_ARRAY_SIZE {
            return Err(WireError::MessageTooLarge);
        }
        Ok(self.read_nul_str(len, limit)?.to_string())
    }

    fn read_sig_str(&mut self, limit: usize) -> Result<&'a str, WireError> {
        let len = self.read_u8(limit)? as usize;
        self.read_nul_str(len, limit)
    }

    fn decode_sig(
        &mut self,
        sig: &SigType,
        limit: usize,
        depth: usize,
    ) -> Result<Value, WireError> {
        if depth > MAX_NESTING_DEPTH {
            return Err(WireError::NestingTooDeep);
        }
        match sig {
            SigType::Byte => Ok(Value::Byte(self.read_u8(limit)?)),
            SigType::Boolean => match self.read_u32(limit)? {
                0 => Ok(Value::Boolean(false)),
                1 => Ok(Value::Boolean(true)),
                other => Err(WireError::InvalidBoolean(other)),
            },
            SigType::Int16 => Ok(Value::Int16(self.read_i16(limit)?)),
            SigType::Uint16 => Ok(Value::Uint16(self.read_u16(limit)?)),
            SigType::Int32 => Ok(Value::Int32(self.read_i32(limit)?)),
            SigType::Uint32 => Ok(Value::Uint32(self.read_u32(limit)?)),
            SigType::Int64 => Ok(Value::Int64(self.read_i64(limit)?)),
            SigType::Uint64 => Ok(Value::Uint64(self.read_u64(limit)?)),
            SigType::Double => Ok(Value::Double(self.read_f64(limit)?)),
            SigType::String => Ok(Value::String(self.read_u32_str(limit)?)),
            SigType::ObjectPath => Ok(Value::ObjectPath(self.read_u32_str(limit)?)),
            SigType::Signature => {
                let s = self.read_sig_str(limit)?;
                parse_signature(s)?;
                Ok(Value::Signature(s.to_string()))
            }
            SigType::UnixFd => Ok(Value::UnixFd(self.read_u32(limit)?)),
            SigType::Array(elem_ty) => {
                if depth + 1 > MAX_NESTING_DEPTH {
                    return Err(WireError::NestingTooDeep);
                }
                let byte_len = self.read_u32(limit)? as usize;
                if byte_len > MAX_ARRAY_SIZE {
                    return Err(WireError::MessageTooLarge);
                }
                if matches!(elem_ty.as_ref(), SigType::Byte) {
                    let bytes = self.take(byte_len, limit)?.to_vec();
                    return Ok(Value::Bytes(bytes));
                }
                self.align(elem_ty.alignment(), limit)?;
                let array_end = self
                    .cursor
                    .checked_add(byte_len)
                    .ok_or(WireError::MessageTooLarge)?;
                if array_end > limit {
                    return Err(WireError::Incomplete { needed: array_end, have: limit });
                }
                let mut items = Vec::new();
                while self.cursor < array_end {
                    items.push(self.decode_sig(elem_ty, array_end, depth + 1)?);
                }
                Ok(Value::Array { elem_sig: elem_ty.to_sig(), items })
            }
            SigType::Struct(field_tys) => {
                if depth + 1 > MAX_NESTING_DEPTH {
                    return Err(WireError::NestingTooDeep);
                }
                self.align(8, limit)?;
                let mut fields = Vec::with_capacity(field_tys.len());
                for ty in field_tys {
                    fields.push(self.decode_sig(ty, limit, depth + 1)?);
                }
                Ok(Value::Struct(fields))
            }
            SigType::DictEntry(k_ty, v_ty) => {
                if depth + 1 > MAX_NESTING_DEPTH {
                    return Err(WireError::NestingTooDeep);
                }
                self.align(8, limit)?;
                let k = self.decode_sig(k_ty, limit, depth + 1)?;
                let v = self.decode_sig(v_ty, limit, depth + 1)?;
                Ok(Value::DictEntry(Box::new(k), Box::new(v)))
            }
            SigType::Variant => {
                if depth + 1 > MAX_NESTING_DEPTH {
                    return Err(WireError::NestingTooDeep);
                }
                let inner_sig_str = self.read_sig_str(limit)?;
                let inner_ty = parse_single_type_at(inner_sig_str, false, depth + 1)?;
                let inner_val = self.decode_sig(&inner_ty, limit, depth + 1)?;
                Ok(Value::Variant(Box::new(inner_val)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_method_call_and_property_get() {
        let call = Message::method_call(
            "org.freedesktop.login1",
            "/org/freedesktop/login1/session/_31",
            "org.freedesktop.login1.Session",
            "SwitchTo",
        )
        .with_serial(42)
        .with_sender(":1.7")
        .arg(3u32);

        let bytes = call.encode().expect("encode method call");
        let (decoded, consumed) = Message::decode(&bytes).expect("decode method call");
        assert_eq!(consumed, bytes.len());
        assert_eq!(decoded, call);
        assert_eq!(decoded.serial(), 42);
        assert_eq!(decoded.sender(), Some(":1.7"));
        assert_eq!(decoded.destination(), Some("org.freedesktop.login1"));
        assert_eq!(decoded.path(), Some("/org/freedesktop/login1/session/_31"));
        assert_eq!(decoded.interface(), Some("org.freedesktop.login1.Session"));
        assert_eq!(decoded.member(), Some("SwitchTo"));

        let prop = Message::property_get(
            "org.freedesktop.login1",
            "/org/freedesktop/login1/session/self",
            "org.freedesktop.login1.Session",
            "Active",
        )
        .with_serial(7);
        let prop_bytes = prop.encode().expect("encode property_get");
        let (prop_dec, _) = Message::decode(&prop_bytes).expect("decode property_get");
        assert_eq!(prop_dec.interface(), Some("org.freedesktop.DBus.Properties"));
        assert_eq!(prop_dec.member(), Some("Get"));
        assert_eq!(
            prop_dec.body(),
            &[
                Value::String("org.freedesktop.login1.Session".into()),
                Value::String("Active".into()),
            ]
        );
    }

    #[test]
    fn round_trip_method_return_error_signal_and_unknown_member() {
        let ret = Message::method_return(9, Some(":1.10".into()))
            .arg(true)
            .arg(42i32);
        let ret_bytes = ret.encode().expect("encode method_return");
        let (ret_dec, _) = Message::decode(&ret_bytes).expect("decode method_return");
        assert_eq!(ret_dec, ret);
        assert_eq!(ret_dec.flags, FLAG_NO_REPLY_EXPECTED);
        assert_eq!(ret_dec.reply_serial(), Some(9));

        let err = Message::error(9, "org.freedesktop.DBus.Error.Failed", Some(":1.10".into()))
            .arg("boom");
        let err_bytes = err.encode().expect("encode error");
        let (err_dec, _) = Message::decode(&err_bytes).expect("decode error");
        assert_eq!(err_dec, err);
        assert_eq!(err_dec.error_name(), Some("org.freedesktop.DBus.Error.Failed"));

        let call = Message::method_call("a.b", "/", "a.b.Iface", "Missing")
            .with_serial(15)
            .with_sender(":1.99");
        let unk = call.unknown_member().expect("unknown_member");
        let unk_bytes = unk.encode().expect("encode unknown_member");
        let (unk_dec, _) = Message::decode(&unk_bytes).expect("decode unknown_member");
        assert_eq!(unk_dec.kind, MessageType::Error);
        assert_eq!(unk_dec.reply_serial(), Some(15));
        assert_eq!(unk_dec.destination(), Some(":1.99"));
        assert_eq!(unk_dec.error_name(), Some("org.freedesktop.DBus.Error.UnknownMember"));
        assert_eq!(unk_dec.body(), &[Value::String("does not have a member Missing".into())]);

        let sig = Message::signal(
            "/org/freedesktop/login1/session/self",
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
        )
        .arg("org.freedesktop.login1.Session")
        .arg(Value::dict_sv(vec![("Active".into(), Value::Boolean(true))]))
        .arg(Value::string_array(Vec::new()));
        let sig_bytes = sig.encode().expect("encode signal");
        let (sig_dec, _) = Message::decode(&sig_bytes).expect("decode signal");
        assert_eq!(sig_dec, sig);
    }

    #[test]
    fn round_trip_seat_struct_unix_fd_and_numeric_types() {
        let mut msg = Message::method_return(5, None).with_unix_fds(1);
        msg.add_value(Value::Variant(Box::new(Value::Struct(vec![
            Value::String("seat0".into()),
            Value::ObjectPath("/org/freedesktop/login1/seat/seat0".into()),
        ]))));
        msg.add_value(Value::UnixFd(0));
        msg.add_value(Value::Double(3.5));
        msg.add_value(Value::Int64(-123_456_789_012));
        msg.add_value(Value::Uint64(987_654_321_098));
        msg.add_value(Value::Int16(-321));
        msg.add_value(Value::Uint16(654));
        msg.add_value(Value::Byte(0xAB));
        msg.add_value(Value::Signature("a{sv}".into()));

        let bytes = msg.encode().expect("encode rich body");
        let (decoded, consumed) = Message::decode(&bytes).expect("decode rich body");
        assert_eq!(consumed, bytes.len());
        assert_eq!(decoded.unix_fds(), Some(1));
        assert_eq!(decoded, msg);
    }

    #[test]
    fn decodes_big_endian_message() {
        // Construct a big-endian METHOD_RETURN with reply_serial=7, body="(ut)" = (42u32, 0x0102030405060708u64).
        let mut fields = Vec::new();
        // Field 5: REPLY_SERIAL = u(7)
        fields.push(FIELD_REPLY_SERIAL);
        fields.push(1);
        fields.push(b'u');
        fields.push(0);
        // cursor at 4 -> already 4-byte aligned
        fields.extend_from_slice(&7u32.to_be_bytes());
        // Pad to 8 bytes for next field (currently len 8 -> aligned)
        // Field 8: SIGNATURE = g("ut")
        fields.push(FIELD_SIGNATURE);
        fields.push(1);
        fields.push(b'g');
        fields.push(0);
        fields.push(2);
        fields.extend_from_slice(b"ut");
        fields.push(0);
        let fields_len = fields.len() as u32;
        while fields.len() % 8 != 0 {
            fields.push(0);
        }

        let mut body = Vec::new();
        body.extend_from_slice(&42u32.to_be_bytes());
        body.extend_from_slice(&[0; 4]); // align to 8 for u64
        body.extend_from_slice(&0x0102_0304_0506_0708u64.to_be_bytes());

        let mut raw = Vec::new();
        raw.push(b'B');
        raw.push(MessageType::MethodReturn as u8);
        raw.push(FLAG_NO_REPLY_EXPECTED);
        raw.push(1);
        raw.extend_from_slice(&(body.len() as u32).to_be_bytes());
        raw.extend_from_slice(&99u32.to_be_bytes());
        raw.extend_from_slice(&fields_len.to_be_bytes());
        raw.extend_from_slice(&fields);
        raw.extend_from_slice(&body);
        // Trailing bytes belonging to a hypothetical next message
        raw.extend_from_slice(&[0xDE, 0xAD]);

        let (msg, consumed) = Message::decode(&raw).expect("decode big-endian");
        assert_eq!(consumed, raw.len() - 2);
        assert_eq!(msg.kind, MessageType::MethodReturn);
        assert_eq!(msg.serial(), 99);
        assert_eq!(msg.reply_serial(), Some(7));
        assert_eq!(msg.body(), &[Value::Uint32(42), Value::Uint64(0x0102_0304_0506_0708)]);
    }

    #[test]
    fn alignment_padding_and_empty_8byte_array() {
        // Test 1/2/4/8 alignment and empty array of 8-byte aligned struct a(tu).
        let msg = Message::method_return(1, None)
            .arg(Value::Byte(1))
            .arg(Value::Int16(2))
            .arg(Value::Byte(3))
            .arg(Value::Uint32(4))
            .arg(Value::Byte(5))
            .arg(Value::Uint64(6))
            .arg(Value::Array { elem_sig: "(tu)".into(), items: Vec::new() })
            .arg(Value::Byte(7));

        let bytes = msg.encode().expect("encode aligned body");
        let (decoded, consumed) = Message::decode(&bytes).expect("decode aligned body");
        assert_eq!(consumed, bytes.len());
        assert_eq!(decoded, msg);

        // Verify empty a(tu) writes 4-byte length 0 + 4 NUL padding bytes for 8-byte element alignment.
        let body_len = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
        let body_start = bytes.len() - body_len;
        let body = &bytes[body_start..];
        // Layout:
        // 0: y(1)
        // 1: pad(1)
        // 2..4: n(2)
        // 4: y(3)
        // 5..8: pad(3)
        // 8..12: u(4)
        // 12: y(5)
        // 13..16: pad(3)
        // 16..24: t(6)
        // 24..28: array len 0u32
        // 28..32: 4 NUL bytes to align element (tu) to 8
        // 32: y(7)
        assert_eq!(body.len(), 33);
        assert_eq!(&body[24..32], &[0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(body[32], 7);
    }

    #[test]
    fn rejects_malformed_inputs() {
        // Incomplete header
        assert_eq!(
            Message::decode(&[b'l', 1, 0]),
            Err(WireError::Incomplete { needed: 16, have: 3 })
        );

        let valid = Message::method_call("a.b", "/", "a.b.C", "Ping")
            .arg("hello")
            .encode()
            .unwrap();

        // Incomplete body
        assert_eq!(
            Message::decode(&valid[..valid.len() - 1]),
            Err(WireError::Incomplete { needed: valid.len(), have: valid.len() - 1 })
        );

        // Invalid endian
        let mut bad = valid.clone();
        bad[0] = b'x';
        assert_eq!(Message::decode(&bad), Err(WireError::InvalidEndian(b'x')));

        // Invalid message type
        let mut bad = valid.clone();
        bad[1] = 9;
        assert_eq!(Message::decode(&bad), Err(WireError::InvalidMessageType(9)));

        // Unsupported version
        let mut bad = valid.clone();
        bad[3] = 2;
        assert_eq!(Message::decode(&bad), Err(WireError::UnsupportedVersion(2)));

        // Zero serial on decode & encode
        let mut bad = valid.clone();
        bad[8..12].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(Message::decode(&bad), Err(WireError::InvalidHeader("zero serial")));
        assert_eq!(
            Message::method_call("a.b", "/", "a.b.C", "Ping")
                .with_serial(0)
                .encode(),
            Err(WireError::InvalidHeader("zero serial"))
        );

        // Zero reply_serial on encode & decode
        assert_eq!(
            Message::method_return(0, None).encode(),
            Err(WireError::InvalidHeader("zero reply serial"))
        );
        let mut reply_raw = Message::method_return(5, None).encode().unwrap();
        // Reply serial value is inside fields (field 5: code(1), siglen(1), 'u', '\0', u32(5))
        let pos = reply_raw[16..]
            .windows(4)
            .position(|w| w == 5u32.to_le_bytes())
            .unwrap()
            + 16;
        reply_raw[pos..pos + 4].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(Message::decode(&reply_raw), Err(WireError::InvalidHeader("zero reply serial")));

        // Invalid boolean 2
        let mut bool_raw = Message::method_return(1, None).arg(true).encode().unwrap();
        let len = bool_raw.len();
        bool_raw[len - 4..len].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(Message::decode(&bool_raw), Err(WireError::InvalidBoolean(2)));

        // Invalid UTF-8
        let mut utf8_raw = valid.clone();
        let len = utf8_raw.len();
        utf8_raw[len - 2] = 0xFF;
        assert_eq!(Message::decode(&utf8_raw), Err(WireError::InvalidUtf8));

        // Missing NUL terminator
        let mut nul_raw = valid.clone();
        let len = nul_raw.len();
        nul_raw[len - 1] = b'!';
        assert_eq!(Message::decode(&nul_raw), Err(WireError::MissingNul));

        // Interior NUL on decode and encode
        let mut inul_raw = valid.clone();
        let len = inul_raw.len();
        inul_raw[len - 3] = 0;
        assert_eq!(Message::decode(&inul_raw), Err(WireError::InteriorNul));
        assert_eq!(
            Message::method_return(1, None).arg("ab\0cd").encode(),
            Err(WireError::InteriorNul)
        );

        // Signature > 255 bytes
        let long_sig = "y".repeat(256);
        assert!(matches!(
            Message::method_return(1, None)
                .arg(Value::Signature(long_sig))
                .encode(),
            Err(WireError::InvalidSignature(_))
        ));

        // Empty struct
        assert!(matches!(
            Message::method_return(1, None)
                .arg(Value::Struct(Vec::new()))
                .encode(),
            Err(WireError::InvalidSignature(_))
        ));

        // Excessive nesting depth (> 64)
        let mut deep = Value::Byte(1);
        for _ in 0..65 {
            deep = Value::Variant(Box::new(deep));
        }
        assert_eq!(
            Message::method_return(1, None).arg(deep).encode(),
            Err(WireError::NestingTooDeep)
        );
        let deep_sig = format!("{}y", "a".repeat(65));
        assert_eq!(parse_signature(&deep_sig), Err(WireError::NestingTooDeep));

        // Invalid header identifiers on encode
        assert_eq!(
            Message::method_call("a.b", "not_a_path", "a.b.C", "Ping").encode(),
            Err(WireError::InvalidHeader("invalid object path"))
        );
        assert_eq!(
            Message::method_call("a.b", "/bad/", "a.b.C", "Ping").encode(),
            Err(WireError::InvalidHeader("invalid object path"))
        );
        assert_eq!(
            Message::method_call("a.b", "/", "nodots", "Ping").encode(),
            Err(WireError::InvalidHeader("invalid interface or error name"))
        );
        assert_eq!(
            Message::method_call("a.b", "/", "a.b.C", "bad.member").encode(),
            Err(WireError::InvalidHeader("invalid member name"))
        );
    }

    #[test]
    fn rejects_duplicate_and_mistyped_header_fields_and_trailing_body() {
        // Duplicate header field 5 (REPLY_SERIAL)
        let mut fields = Vec::new();
        for _ in 0..2 {
            while fields.len() % 8 != 0 {
                fields.push(0);
            }
            fields.push(FIELD_REPLY_SERIAL);
            fields.push(1);
            fields.push(b'u');
            fields.push(0);
            fields.extend_from_slice(&1u32.to_le_bytes());
        }
        let raw_dup = raw_le_msg(MessageType::MethodReturn, 1, &fields, &[]);
        assert_eq!(
            Message::decode(&raw_dup),
            Err(WireError::InvalidHeader("duplicate header field"))
        );

        // Wrong variant type for field 1 (PATH must be 'o', give 's')
        let mut fields = vec![FIELD_PATH, 1, b's', 0];
        fields.extend_from_slice(&1u32.to_le_bytes());
        fields.extend_from_slice(b"/\0");
        let raw_bad_type = raw_le_msg(MessageType::MethodCall, 1, &fields, &[]);
        assert_eq!(
            Message::decode(&raw_bad_type),
            Err(WireError::InvalidHeader("invalid header field type"))
        );

        // Unknown header field code (e.g. 99) is ignored cleanly
        let mut fields = vec![FIELD_REPLY_SERIAL, 1, b'u', 0];
        fields.extend_from_slice(&3u32.to_le_bytes());
        while fields.len() % 8 != 0 {
            fields.push(0);
        }
        fields.extend_from_slice(&[99, 1, b'y', 0, 0x42]);
        let raw_unknown = raw_le_msg(MessageType::MethodReturn, 1, &fields, &[]);
        let (dec, _) = Message::decode(&raw_unknown).expect("unknown header field ignored");
        assert_eq!(dec.reply_serial(), Some(3));

        // Body present without SIGNATURE header field
        let fields = vec![FIELD_REPLY_SERIAL, 1, b'u', 0, 1, 0, 0, 0];
        let raw_nosig = raw_le_msg(MessageType::MethodReturn, 1, &fields, &[1, 2, 3, 4]);
        assert_eq!(
            Message::decode(&raw_nosig),
            Err(WireError::InvalidHeader("body present without signature"))
        );

        // Trailing body bytes beyond declared SIGNATURE
        let mut fields = vec![FIELD_REPLY_SERIAL, 1, b'u', 0, 1, 0, 0, 0];
        fields.extend_from_slice(&[FIELD_SIGNATURE, 1, b'g', 0, 1, b'y', 0]);
        let raw_trailing = raw_le_msg(MessageType::MethodReturn, 1, &fields, &[0x11, 0x22]);
        assert_eq!(
            Message::decode(&raw_trailing),
            Err(WireError::InvalidHeader("trailing bytes in message body"))
        );
    }

    fn raw_le_msg(kind: MessageType, serial: u32, fields: &[u8], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(b'l');
        out.push(kind as u8);
        out.push(0);
        out.push(1);
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&serial.to_le_bytes());
        out.extend_from_slice(&(fields.len() as u32).to_le_bytes());
        out.extend_from_slice(fields);
        while out.len() % 8 != 0 {
            out.push(0);
        }
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn allow_interactive_auth_sets_header_flag_and_round_trips() {
        let call = Message::method_call(
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.Screencast",
            "CreateSession",
        )
        .with_serial(11)
        .with_flags(FLAG_NO_REPLY_EXPECTED)
        .allow_interactive_auth()
        .arg("session_token");

        assert_eq!(call.flags, FLAG_NO_REPLY_EXPECTED | FLAG_ALLOW_INTERACTIVE_AUTHORIZATION);

        let bytes = call
            .encode()
            .expect("encode call with interactive auth flag");
        assert_eq!(bytes[2], FLAG_NO_REPLY_EXPECTED | FLAG_ALLOW_INTERACTIVE_AUTHORIZATION);

        let (decoded, consumed) = Message::decode(&bytes).expect("decode call");
        assert_eq!(consumed, bytes.len());
        assert_eq!(decoded.flags, FLAG_NO_REPLY_EXPECTED | FLAG_ALLOW_INTERACTIVE_AUTHORIZATION);
        assert_eq!(decoded, call);
    }

    #[test]
    fn peek_frame_len_handles_short_little_endian_big_endian_and_oversized() {
        // Short buffers (< 16 bytes)
        assert_eq!(Message::peek_frame_len(&[]), Ok(None));
        assert_eq!(Message::peek_frame_len(&[b'l'; 15]), Ok(None));

        // Little-endian full message and header-only slice
        let le_msg = Message::method_call("a.b", "/", "a.b.C", "Ping")
            .arg("hello")
            .encode()
            .unwrap();
        assert_eq!(Message::peek_frame_len(&le_msg), Ok(Some(le_msg.len())));
        assert_eq!(Message::peek_frame_len(&le_msg[..HEADER_LEN]), Ok(Some(le_msg.len())));

        // Big-endian header with fields_len = 5 (aligns to 8) and body_len = 12 => 16 + 8 + 12 = 36
        let mut be_hdr = Vec::new();
        be_hdr.push(b'B');
        be_hdr.push(MessageType::MethodReturn as u8);
        be_hdr.push(FLAG_NO_REPLY_EXPECTED);
        be_hdr.push(PROTOCOL_VERSION);
        be_hdr.extend_from_slice(&12u32.to_be_bytes());
        be_hdr.extend_from_slice(&1u32.to_be_bytes());
        be_hdr.extend_from_slice(&5u32.to_be_bytes());
        assert_eq!(Message::peek_frame_len(&be_hdr), Ok(Some(36)));

        // Invalid endianness
        let mut bad_endian = be_hdr.clone();
        bad_endian[0] = b'x';
        assert_eq!(Message::peek_frame_len(&bad_endian), Err(WireError::InvalidEndian(b'x')));

        // Invalid message type
        let mut bad_type = be_hdr.clone();
        bad_type[1] = 0;
        assert_eq!(Message::peek_frame_len(&bad_type), Err(WireError::InvalidMessageType(0)));

        // Unsupported protocol version
        let mut bad_ver = be_hdr.clone();
        bad_ver[3] = 2;
        assert_eq!(Message::peek_frame_len(&bad_ver), Err(WireError::UnsupportedVersion(2)));

        // Oversized header fields (> MAX_ARRAY_SIZE)
        let mut big_fields = be_hdr.clone();
        let over_array = (MAX_ARRAY_SIZE as u32) + 1;
        big_fields[12..16].copy_from_slice(&over_array.to_be_bytes());
        assert_eq!(Message::peek_frame_len(&big_fields), Err(WireError::MessageTooLarge));

        // Total message size exceeding MAX_MESSAGE_SIZE (fields within MAX_ARRAY_SIZE, body pushes over)
        let mut big_total = be_hdr;
        let max_fields = MAX_ARRAY_SIZE as u32;
        let body_len = (MAX_MESSAGE_SIZE - HEADER_LEN - MAX_ARRAY_SIZE + 1) as u32;
        big_total[4..8].copy_from_slice(&body_len.to_be_bytes());
        big_total[12..16].copy_from_slice(&max_fields.to_be_bytes());
        assert_eq!(Message::peek_frame_len(&big_total), Err(WireError::MessageTooLarge));
    }

    #[test]
    fn bytes_round_trips_empty_nonempty_variant_aay_and_struct() {
        let msg = Message::method_return(7, Some(":1.42".into()))
            .arg(Value::Bytes(vec![]))
            .arg(Value::Bytes(vec![1, 2, 3, 255]))
            .arg(Value::Variant(Box::new(Value::Bytes(vec![10, 20, 30]))))
            .arg(Value::Array {
                elem_sig: "ay".to_string(),
                items: vec![Value::Bytes(vec![0xAA, 0xBB, 0xCC]), Value::Bytes(vec![0xDD, 0xEE])],
            })
            .arg(Value::Struct(vec![
                Value::Int32(-12),
                Value::Int32(34),
                Value::Bytes(vec![5, 6, 7, 8, 9]),
            ]));

        let encoded = msg.encode().expect("encode Value::Bytes variants");
        let (decoded, consumed) = Message::decode(&encoded).expect("decode Value::Bytes variants");
        assert_eq!(consumed, encoded.len());
        assert_eq!(decoded, msg);
    }

    #[test]
    fn legacy_byte_array_encodes_and_decodes_as_bytes() {
        let legacy = Message::method_return(9, None).arg(Value::Array {
            elem_sig: "y".to_string(),
            items: vec![Value::Byte(7), Value::Byte(9)],
        });

        let encoded = legacy.encode().expect("encode legacy byte array");
        let (decoded, consumed) = Message::decode(&encoded).expect("decode legacy byte array");
        assert_eq!(consumed, encoded.len());
        assert_eq!(decoded.body(), &[Value::Bytes(vec![7, 9])]);
    }

    #[test]
    fn bytes_respects_max_nesting_depth() {
        // 63 outer Variants + Bytes (depth 64 for `ay`) is within MAX_NESTING_DEPTH (64).
        let mut ok_variant = Value::Bytes(vec![1]);
        for _ in 0..(MAX_NESTING_DEPTH - 1) {
            ok_variant = Value::Variant(Box::new(ok_variant));
        }
        let ok_encoded = Message::method_return(1, None)
            .arg(ok_variant.clone())
            .encode()
            .expect("64 total levels should succeed");
        let (ok_decoded, _) = Message::decode(&ok_encoded).expect("decode max-depth Bytes");
        assert_eq!(ok_decoded.body(), &[ok_variant]);

        // 64 outer Variants + Bytes pushes `ay` past MAX_NESTING_DEPTH.
        let mut too_deep_variant = Value::Bytes(vec![1]);
        for _ in 0..MAX_NESTING_DEPTH {
            too_deep_variant = Value::Variant(Box::new(too_deep_variant));
        }
        assert_eq!(
            Message::method_return(1, None)
                .arg(too_deep_variant)
                .encode(),
            Err(WireError::NestingTooDeep)
        );

        // Nested arrays (`a...ay`) also enforce MAX_NESTING_DEPTH.
        let mut too_deep_arr = Value::Bytes(vec![1]);
        let mut inner_sig = "ay".to_string();
        for _ in 0..MAX_NESTING_DEPTH {
            too_deep_arr = Value::Array { elem_sig: inner_sig.clone(), items: vec![too_deep_arr] };
            inner_sig = format!("a{inner_sig}");
        }
        assert_eq!(
            Message::method_return(1, None).arg(too_deep_arr).encode(),
            Err(WireError::NestingTooDeep)
        );
    }
}
