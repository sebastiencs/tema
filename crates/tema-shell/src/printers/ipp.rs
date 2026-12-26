use std::{
    collections::BTreeMap,
    io::{ErrorKind, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::Duration,
};

use super::{
    JobState, MarkerSupply, PpdEntry, PrintJob, PrinterInfo, PrinterOptions, PrinterState,
    PrintersError, CUPS_TESTPRINT_PATH,
};

pub const OP_PRINT_JOB: u16 = 0x0002;
pub const OP_GET_JOBS: u16 = 0x000A;
pub const OP_GET_PRINTER_ATTRIBUTES: u16 = 0x000B;
pub const OP_CUPS_GET_DEFAULT: u16 = 0x4001;
pub const OP_CUPS_GET_PRINTERS: u16 = 0x4002;
pub const OP_CUPS_GET_PPDS: u16 = 0x400C;

pub const STATUS_OK: u16 = 0x0000;
pub const STATUS_OK_IGNORED_OR_SUBSTITUTED: u16 = 0x0001;
pub const STATUS_CLIENT_NOT_FOUND: u16 = 0x0406;

pub const TAG_OPERATION_ATTRIBUTES: u8 = 0x01;
pub const TAG_JOB_ATTRIBUTES: u8 = 0x02;
pub const TAG_END_OF_ATTRIBUTES: u8 = 0x03;
pub const TAG_PRINTER_ATTRIBUTES: u8 = 0x04;
pub const TAG_UNSUPPORTED_ATTRIBUTES: u8 = 0x05;

pub const VAL_UNSUPPORTED: u8 = 0x10;
pub const VAL_UNKNOWN: u8 = 0x12;
pub const VAL_NO_VALUE: u8 = 0x13;
pub const VAL_INTEGER: u8 = 0x21;
pub const VAL_BOOLEAN: u8 = 0x22;
pub const VAL_ENUM: u8 = 0x23;
pub const VAL_OCTET_STRING: u8 = 0x30;
pub const VAL_DATETIME: u8 = 0x31;
pub const VAL_RESOLUTION: u8 = 0x32;
pub const VAL_RANGE_OF_INTEGER: u8 = 0x33;
pub const VAL_TEXT_WITH_LANG: u8 = 0x35;
pub const VAL_NAME_WITH_LANG: u8 = 0x36;
pub const VAL_TEXT_WITHOUT_LANG: u8 = 0x41;
pub const VAL_NAME_WITHOUT_LANG: u8 = 0x42;
pub const VAL_KEYWORD: u8 = 0x44;
pub const VAL_URI: u8 = 0x45;
pub const VAL_URI_SCHEME: u8 = 0x46;
pub const VAL_CHARSET: u8 = 0x47;
pub const VAL_NATURAL_LANGUAGE: u8 = 0x48;
pub const VAL_MIME_MEDIA_TYPE: u8 = 0x49;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
const PPDS_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_IPP_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;

const EMBEDDED_TEST_PDF: &[u8] = b"%PDF-1.4\n\
1 0 obj\n\
<< /Type /Catalog /Pages 2 0 R >>\n\
endobj\n\
2 0 obj\n\
<< /Type /Pages /Kids [3 0 R] /Count 1 >>\n\
endobj\n\
3 0 obj\n\
<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>\n\
endobj\n\
4 0 obj\n\
<< /Length 45 >>\n\
stream\n\
BT /F1 18 Tf 72 720 Td (Tema Test Page) Tj ET\n\
endstream\n\
endobj\n\
5 0 obj\n\
<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\n\
endobj\n\
xref\n\
0 6\n\
0000000000 65535 f \n\
0000000009 00000 n \n\
0000000058 00000 n \n\
0000000115 00000 n \n\
0000000241 00000 n \n\
0000000336 00000 n \n\
trailer\n\
<< /Size 6 /Root 1 0 R >>\n\
startxref\n\
406\n\
%%EOF\n";

#[derive(Clone, Debug, PartialEq, Eq)]
enum IppValue {
    Unsupported,
    Unknown,
    NoValue,
    Integer(i32),
    Boolean(bool),
    Enum(i32),
    Resolution {
        x: i32,
        y: i32,
        units: u8,
    },
    #[cfg_attr(not(test), allow(dead_code))]
    RangeOfInteger(i32, i32),
    Text(String),
    #[cfg_attr(not(test), allow(dead_code))]
    Other(u8, Vec<u8>),
}

impl IppValue {
    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_i32(&self) -> Option<i32> {
        match self {
            Self::Integer(v) | Self::Enum(v) => Some(*v),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Boolean(b) => Some(*b),
            _ => None,
        }
    }

    fn as_option_string(&self) -> Option<String> {
        match self {
            Self::Text(s) => Some(s.clone()),
            Self::Integer(v) | Self::Enum(v) => Some(v.to_string()),
            Self::Resolution { x, y, units } => Some(format_ipp_resolution(*x, *y, *units)),
            Self::Boolean(b) => Some(b.to_string()),
            Self::Unsupported
            | Self::Unknown
            | Self::NoValue
            | Self::RangeOfInteger(_, _)
            | Self::Other(_, _) => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct IppGroup {
    tag: u8,
    attrs: BTreeMap<String, Vec<IppValue>>,
}

impl IppGroup {
    fn get_str(&self, name: &str) -> Option<String> {
        self.attrs
            .get(name)?
            .iter()
            .find_map(|v| v.as_str().map(ToOwned::to_owned))
    }

    fn get_strs(&self, name: &str) -> Vec<String> {
        self.attrs
            .get(name)
            .map(|vals| {
                vals.iter()
                    .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn get_i32(&self, name: &str) -> Option<i32> {
        self.attrs.get(name)?.iter().find_map(IppValue::as_i32)
    }

    fn get_i32s(&self, name: &str) -> Vec<i32> {
        self.attrs
            .get(name)
            .map(|vals| vals.iter().filter_map(IppValue::as_i32).collect())
            .unwrap_or_default()
    }

    fn get_bool(&self, name: &str) -> Option<bool> {
        self.attrs.get(name)?.iter().find_map(IppValue::as_bool)
    }

    fn get_option_strings(&self, name: &str) -> Vec<String> {
        self.attrs
            .get(name)
            .map(|vals| vals.iter().filter_map(IppValue::as_option_string).collect())
            .unwrap_or_default()
    }

    fn get_option_default(&self, name: &str) -> Option<String> {
        self.attrs
            .get(name)?
            .iter()
            .find_map(IppValue::as_option_string)
    }
}

struct IppRequestBuilder {
    buf: Vec<u8>,
}

impl IppRequestBuilder {
    fn new(operation_id: u16, request_id: i32) -> Self {
        let mut buf = Vec::with_capacity(256);
        buf.extend_from_slice(&[2, 0]);
        buf.extend_from_slice(&operation_id.to_be_bytes());
        buf.extend_from_slice(&request_id.to_be_bytes());
        buf.push(TAG_OPERATION_ATTRIBUTES);

        let mut builder = Self { buf };
        builder.write_str(VAL_CHARSET, "attributes-charset", "utf-8");
        builder.write_str(VAL_NATURAL_LANGUAGE, "attributes-natural-language", "en");
        builder
    }

    fn write_attr(&mut self, tag: u8, name: &str, raw_bytes: &[u8]) {
        let name_bytes = name.as_bytes();
        let name_len = u16::try_from(name_bytes.len()).unwrap_or(u16::MAX);
        let val_len = u16::try_from(raw_bytes.len()).unwrap_or(u16::MAX);
        self.buf.push(tag);
        self.buf.extend_from_slice(&name_len.to_be_bytes());
        self.buf
            .extend_from_slice(&name_bytes[..usize::from(name_len)]);
        self.buf.extend_from_slice(&val_len.to_be_bytes());
        self.buf
            .extend_from_slice(&raw_bytes[..usize::from(val_len)]);
    }

    fn write_str(&mut self, tag: u8, name: &str, value: &str) {
        self.write_attr(tag, name, value.as_bytes());
    }

    fn write_strs(&mut self, tag: u8, name: &str, values: &[&str]) {
        for (idx, value) in values.iter().enumerate() {
            let attr_name = if idx == 0 { name } else { "" };
            self.write_str(tag, attr_name, value);
        }
    }

    fn write_bool(&mut self, name: &str, value: bool) {
        self.write_attr(VAL_BOOLEAN, name, &[u8::from(value)]);
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn write_i32(&mut self, tag: u8, name: &str, value: i32) {
        self.write_attr(tag, name, &value.to_be_bytes());
    }

    fn finish(mut self) -> Vec<u8> {
        self.buf.push(TAG_END_OF_ATTRIBUTES);
        self.buf
    }

    fn finish_with_data(mut self, data: &[u8]) -> Vec<u8> {
        self.buf.push(TAG_END_OF_ATTRIBUTES);
        self.buf.extend_from_slice(data);
        self.buf
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct IppResponse {
    version: (u8, u8),
    status_code: u16,
    request_id: i32,
    groups: Vec<IppGroup>,
}

impl IppResponse {
    fn decode(bytes: &[u8]) -> Result<Self, PrintersError> {
        if bytes.len() < 8 {
            return Err(PrintersError::Protocol("IPP response shorter than 8-byte header".into()));
        }
        let version = (bytes[0], bytes[1]);
        let status_code = u16::from_be_bytes([bytes[2], bytes[3]]);
        let request_id = i32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);

        let mut pos = 8;
        let mut groups = Vec::new();
        let mut current_group: Option<IppGroup> = None;
        let mut last_attr_name: Option<String> = None;
        let mut saw_end = false;

        while pos < bytes.len() {
            let tag = bytes[pos];
            pos += 1;

            if tag <= 0x0F {
                if tag == TAG_END_OF_ATTRIBUTES {
                    if let Some(group) = current_group.take() {
                        groups.push(group);
                    }
                    saw_end = true;
                    break;
                }
                if let Some(group) = current_group.take() {
                    groups.push(group);
                }
                current_group = Some(IppGroup { tag, attrs: BTreeMap::new() });
                last_attr_name = None;
                continue;
            }

            let Some(group) = current_group.as_mut() else {
                return Err(PrintersError::Protocol(
                    "IPP attribute encountered before group delimiter".into(),
                ));
            };

            let name_len = usize::from(read_u16(bytes, &mut pos)?);
            let name_bytes = read_slice(bytes, &mut pos, name_len)?;
            let val_len = usize::from(read_u16(bytes, &mut pos)?);
            let val_bytes = read_slice(bytes, &mut pos, val_len)?;

            let attr_name = if name_len > 0 {
                let name = std::str::from_utf8(name_bytes)
                    .map_err(|_| {
                        PrintersError::Protocol("invalid UTF-8 in IPP attribute name".into())
                    })?
                    .to_string();
                last_attr_name = Some(name.clone());
                name
            } else {
                last_attr_name.clone().ok_or_else(|| {
                    PrintersError::Protocol("orphan multi-value IPP attribute continuation".into())
                })?
            };

            let value = decode_value(tag, val_bytes)?;
            group.attrs.entry(attr_name).or_default().push(value);
        }

        if !saw_end {
            return Err(PrintersError::Protocol(
                "truncated IPP response: missing end-of-attributes tag".into(),
            ));
        }

        Ok(Self { version, status_code, request_id, groups })
    }

    fn status_message(&self) -> String {
        self.groups
            .iter()
            .filter(|g| g.tag == TAG_OPERATION_ATTRIBUTES)
            .find_map(|g| g.get_str("status-message"))
            .unwrap_or_else(|| "unknown IPP error".to_string())
    }

    fn check_status(&self) -> Result<(), PrintersError> {
        if self.status_code <= 0x00FF {
            Ok(())
        } else {
            Err(PrintersError::IppStatus { code: self.status_code, message: self.status_message() })
        }
    }
}

fn read_u16(bytes: &[u8], pos: &mut usize) -> Result<u16, PrintersError> {
    let slice = read_slice(bytes, pos, 2)?;
    Ok(u16::from_be_bytes([slice[0], slice[1]]))
}

fn read_slice<'a>(bytes: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8], PrintersError> {
    let end = pos
        .checked_add(len)
        .ok_or_else(|| PrintersError::Protocol("IPP length overflow".into()))?;
    if end > bytes.len() {
        return Err(PrintersError::Protocol("truncated IPP attribute payload".into()));
    }
    let slice = &bytes[*pos..end];
    *pos = end;
    Ok(slice)
}

fn decode_value(tag: u8, val: &[u8]) -> Result<IppValue, PrintersError> {
    match tag {
        VAL_UNSUPPORTED => {
            if !val.is_empty() {
                return Err(PrintersError::Protocol(
                    "non-empty out-of-band unsupported value".into(),
                ));
            }
            Ok(IppValue::Unsupported)
        }
        VAL_UNKNOWN => {
            if !val.is_empty() {
                return Err(PrintersError::Protocol("non-empty out-of-band unknown value".into()));
            }
            Ok(IppValue::Unknown)
        }
        VAL_NO_VALUE => {
            if !val.is_empty() {
                return Err(PrintersError::Protocol("non-empty out-of-band no-value".into()));
            }
            Ok(IppValue::NoValue)
        }
        VAL_INTEGER => {
            if val.len() != 4 {
                return Err(PrintersError::Protocol(format!(
                    "invalid IPP integer length: {}",
                    val.len()
                )));
            }
            Ok(IppValue::Integer(i32::from_be_bytes([val[0], val[1], val[2], val[3]])))
        }
        VAL_BOOLEAN => {
            if val.len() != 1 {
                return Err(PrintersError::Protocol(format!(
                    "invalid IPP boolean length: {}",
                    val.len()
                )));
            }
            Ok(IppValue::Boolean(val[0] != 0))
        }
        VAL_ENUM => {
            if val.len() != 4 {
                return Err(PrintersError::Protocol(format!(
                    "invalid IPP enum length: {}",
                    val.len()
                )));
            }
            Ok(IppValue::Enum(i32::from_be_bytes([val[0], val[1], val[2], val[3]])))
        }
        VAL_RESOLUTION => {
            if val.len() != 9 {
                return Err(PrintersError::Protocol(format!(
                    "invalid IPP resolution length: {}",
                    val.len()
                )));
            }
            Ok(IppValue::Resolution {
                x: i32::from_be_bytes([val[0], val[1], val[2], val[3]]),
                y: i32::from_be_bytes([val[4], val[5], val[6], val[7]]),
                units: val[8],
            })
        }
        VAL_RANGE_OF_INTEGER => {
            if val.len() != 8 {
                return Err(PrintersError::Protocol(format!(
                    "invalid IPP rangeOfInteger length: {}",
                    val.len()
                )));
            }
            Ok(IppValue::RangeOfInteger(
                i32::from_be_bytes([val[0], val[1], val[2], val[3]]),
                i32::from_be_bytes([val[4], val[5], val[6], val[7]]),
            ))
        }
        VAL_TEXT_WITH_LANG | VAL_NAME_WITH_LANG => {
            if val.len() < 4 {
                return Err(PrintersError::Protocol("truncated IPP with-language value".into()));
            }
            let lang_len = usize::from(u16::from_be_bytes([val[0], val[1]]));
            let text_len_offset = 2 + lang_len;
            if text_len_offset + 2 > val.len() {
                return Err(PrintersError::Protocol(
                    "truncated IPP with-language text length".into(),
                ));
            }
            let text_len =
                usize::from(u16::from_be_bytes([val[text_len_offset], val[text_len_offset + 1]]));
            let text_start = text_len_offset + 2;
            if text_start + text_len != val.len() {
                return Err(PrintersError::Protocol(
                    "invalid IPP with-language payload length".into(),
                ));
            }
            let text = std::str::from_utf8(&val[text_start..])
                .map_err(|_| {
                    PrintersError::Protocol("invalid UTF-8 in IPP with-language text".into())
                })?
                .to_string();
            Ok(IppValue::Text(text))
        }
        VAL_TEXT_WITHOUT_LANG
        | VAL_NAME_WITHOUT_LANG
        | VAL_KEYWORD
        | VAL_URI
        | VAL_URI_SCHEME
        | VAL_CHARSET
        | VAL_NATURAL_LANGUAGE
        | VAL_MIME_MEDIA_TYPE => {
            let s = std::str::from_utf8(val)
                .map_err(|_| PrintersError::Protocol("invalid UTF-8 in IPP string value".into()))?
                .to_string();
            Ok(IppValue::Text(s))
        }
        _ => Ok(IppValue::Other(tag, val.to_vec())),
    }
}

fn map_connect_error(err: std::io::Error) -> PrintersError {
    match err.kind() {
        ErrorKind::NotFound | ErrorKind::ConnectionRefused | ErrorKind::PermissionDenied => {
            PrintersError::CupsUnavailable(err.to_string())
        }
        _ => PrintersError::Protocol(format!("Unix socket error: {err}")),
    }
}

fn send_ipp(
    socket_path: &Path,
    resource: &str,
    request_bytes: &[u8],
    timeout: Duration,
) -> Result<IppResponse, PrintersError> {
    let mut stream = UnixStream::connect(socket_path).map_err(map_connect_error)?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| PrintersError::Protocol(format!("failed to set socket read timeout: {e}")))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|e| PrintersError::Protocol(format!("failed to set socket write timeout: {e}")))?;

    let header = format!(
        "POST {resource} HTTP/1.1\r\n\
         Host: localhost\r\n\
         Content-Type: application/ipp\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n",
        request_bytes.len()
    );
    stream
        .write_all(header.as_bytes())
        .and_then(|()| stream.write_all(request_bytes))
        .and_then(|()| stream.flush())
        .map_err(|e| PrintersError::Protocol(format!("failed writing HTTP/IPP request: {e}")))?;

    let body = read_http_response(&mut stream)?;
    IppResponse::decode(&body)
}

fn read_http_response(stream: &mut UnixStream) -> Result<Vec<u8>, PrintersError> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];

    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HTTP_HEADER_BYTES {
            return Err(PrintersError::Protocol("HTTP response headers exceed limit".into()));
        }
        let n = stream
            .read(&mut tmp)
            .map_err(|e| PrintersError::Protocol(format!("failed reading HTTP headers: {e}")))?;
        if n == 0 {
            return Err(PrintersError::Protocol(
                "unexpected EOF before HTTP response headers completed".into(),
            ));
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let header_bytes = &buf[..header_end];
    let header_str = std::str::from_utf8(header_bytes)
        .map_err(|_| PrintersError::Protocol("non-UTF-8 HTTP response headers".into()))?;

    let mut lines = header_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| PrintersError::Protocol("missing HTTP status line".into()))?;
    let http_status = parse_http_status_line(status_line)?;
    if !(200..300).contains(&http_status) {
        return Err(PrintersError::Protocol(format!("HTTP status error: {http_status}")));
    }

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, val)) = line.split_once(':') {
            let name = name.trim();
            let val = val.trim();
            if name.eq_ignore_ascii_case("content-length") {
                let len = val.parse::<usize>().map_err(|_| {
                    PrintersError::Protocol(format!("invalid Content-Length header: {val}"))
                })?;
                if len > MAX_IPP_RESPONSE_BYTES {
                    return Err(PrintersError::Protocol(format!(
                        "Content-Length {len} exceeds 32 MiB limit"
                    )));
                }
                content_length = Some(len);
            } else if name.eq_ignore_ascii_case("transfer-encoding")
                && val
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
            {
                is_chunked = true;
            }
        }
    }

    let initial_body = &buf[header_end + 4..];

    if is_chunked {
        read_chunked_body(stream, initial_body)
    } else if let Some(len) = content_length {
        read_exact_body(stream, initial_body, len)
    } else {
        read_eof_body(stream, initial_body)
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_http_status_line(line: &str) -> Result<u16, PrintersError> {
    let mut parts = line.split_ascii_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| PrintersError::Protocol("empty HTTP status line".into()))?;
    if !version.starts_with("HTTP/") {
        return Err(PrintersError::Protocol(format!("invalid HTTP status line: {line}")));
    }
    let code_str = parts
        .next()
        .ok_or_else(|| PrintersError::Protocol(format!("missing HTTP status code: {line}")))?;
    code_str
        .parse::<u16>()
        .map_err(|_| PrintersError::Protocol(format!("invalid HTTP status code: {code_str}")))
}

fn read_exact_body(
    stream: &mut UnixStream,
    initial: &[u8],
    len: usize,
) -> Result<Vec<u8>, PrintersError> {
    if initial.len() >= len {
        return Ok(initial[..len].to_vec());
    }
    let mut out = Vec::with_capacity(len);
    out.extend_from_slice(initial);
    let mut tmp = [0u8; 8192];
    while out.len() < len {
        let remaining = len - out.len();
        let to_read = remaining.min(tmp.len());
        let n = stream
            .read(&mut tmp[..to_read])
            .map_err(|e| PrintersError::Protocol(format!("failed reading HTTP body: {e}")))?;
        if n == 0 {
            return Err(PrintersError::Protocol(
                "truncated HTTP body before Content-Length".into(),
            ));
        }
        out.extend_from_slice(&tmp[..n]);
    }
    Ok(out)
}

fn read_eof_body(stream: &mut UnixStream, initial: &[u8]) -> Result<Vec<u8>, PrintersError> {
    if initial.len() > MAX_IPP_RESPONSE_BYTES {
        return Err(PrintersError::Protocol("IPP response exceeds 32 MiB limit".into()));
    }
    let mut out = Vec::with_capacity(initial.len());
    out.extend_from_slice(initial);
    let mut tmp = [0u8; 8192];
    loop {
        let n = stream
            .read(&mut tmp)
            .map_err(|e| PrintersError::Protocol(format!("failed reading HTTP body: {e}")))?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > MAX_IPP_RESPONSE_BYTES {
            return Err(PrintersError::Protocol("IPP response exceeds 32 MiB limit".into()));
        }
        out.extend_from_slice(&tmp[..n]);
    }
    Ok(out)
}

fn read_chunked_body(stream: &mut UnixStream, initial: &[u8]) -> Result<Vec<u8>, PrintersError> {
    let mut buf = initial.to_vec();
    let mut cursor = 0usize;
    let mut out = Vec::new();
    let mut tmp = [0u8; 8192];

    loop {
        let line_rel_end = loop {
            if let Some(pos) = buf[cursor..].windows(2).position(|w| w == b"\r\n") {
                break pos;
            }
            if cursor > 0 {
                buf.drain(..cursor);
                cursor = 0;
            }
            if buf.len() >= MAX_HTTP_HEADER_BYTES {
                return Err(PrintersError::Protocol("chunk header exceeds limit".into()));
            }
            let n = stream.read(&mut tmp).map_err(|e| {
                PrintersError::Protocol(format!("failed reading chunk header: {e}"))
            })?;
            if n == 0 {
                return Err(PrintersError::Protocol(
                    "unexpected EOF reading chunked HTTP body".into(),
                ));
            }
            buf.extend_from_slice(&tmp[..n]);
        };

        let line_end = cursor + line_rel_end;
        let line_str = std::str::from_utf8(&buf[cursor..line_end])
            .map_err(|_| PrintersError::Protocol("non-UTF-8 chunk size line".into()))?;
        let hex_part = line_str.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(hex_part, 16)
            .map_err(|_| PrintersError::Protocol(format!("invalid chunk size: {hex_part}")))?;
        cursor = line_end + 2;

        if chunk_size == 0 {
            // Consume trailing headers up to the final empty CRLF line.
            loop {
                let trailer_rel_end = loop {
                    if let Some(pos) = buf[cursor..].windows(2).position(|w| w == b"\r\n") {
                        break pos;
                    }
                    if cursor > 0 {
                        buf.drain(..cursor);
                        cursor = 0;
                    }
                    let n = stream.read(&mut tmp).map_err(|e| {
                        PrintersError::Protocol(format!("failed reading chunk trailer: {e}"))
                    })?;
                    if n == 0 {
                        return Ok(out);
                    }
                    buf.extend_from_slice(&tmp[..n]);
                };
                let is_empty = trailer_rel_end == 0;
                cursor += trailer_rel_end + 2;
                if is_empty {
                    return Ok(out);
                }
            }
        }

        let new_total = out
            .len()
            .checked_add(chunk_size)
            .filter(|&total| total <= MAX_IPP_RESPONSE_BYTES)
            .ok_or_else(|| {
                PrintersError::Protocol("chunked IPP response exceeds 32 MiB limit".into())
            })?;
        out.reserve(new_total - out.len());

        let needed = chunk_size + 2;
        while buf.len() - cursor < needed {
            if cursor > 0 {
                buf.drain(..cursor);
                cursor = 0;
            }
            let n = stream
                .read(&mut tmp)
                .map_err(|e| PrintersError::Protocol(format!("failed reading chunk data: {e}")))?;
            if n == 0 {
                return Err(PrintersError::Protocol(
                    "unexpected EOF inside HTTP chunk payload".into(),
                ));
            }
            buf.extend_from_slice(&tmp[..n]);
        }

        if &buf[cursor + chunk_size..cursor + chunk_size + 2] != b"\r\n" {
            return Err(PrintersError::Protocol(
                "missing CRLF terminator after HTTP chunk data".into(),
            ));
        }

        out.extend_from_slice(&buf[cursor..cursor + chunk_size]);
        cursor += needed;
    }
}

pub fn get_default_printer(socket_path: &Path) -> Result<Option<String>, PrintersError> {
    let mut req = IppRequestBuilder::new(OP_CUPS_GET_DEFAULT, 1);
    req.write_strs(VAL_KEYWORD, "requested-attributes", &["printer-name"]);
    let resp = send_ipp(socket_path, "/", &req.finish(), DEFAULT_TIMEOUT)?;
    if resp.status_code == STATUS_CLIENT_NOT_FOUND {
        return Ok(None);
    }
    resp.check_status()?;
    let name = resp
        .groups
        .iter()
        .filter(|g| g.tag == TAG_PRINTER_ATTRIBUTES)
        .find_map(|g| g.get_str("printer-name"));
    Ok(name)
}

pub fn get_printers(socket_path: &Path) -> Result<Vec<PrinterInfo>, PrintersError> {
    let default_name = get_default_printer(socket_path)?;

    let mut req = IppRequestBuilder::new(OP_CUPS_GET_PRINTERS, 2);
    req.write_strs(
        VAL_KEYWORD,
        "requested-attributes",
        &[
            "printer-name",
            "printer-info",
            "printer-location",
            "printer-make-and-model",
            "device-uri",
            "printer-state",
            "printer-state-reasons",
            "printer-state-message",
            "printer-is-accepting-jobs",
            "printer-is-shared",
            "marker-names",
            "marker-colors",
            "marker-levels",
            "marker-types",
        ],
    );

    let resp = send_ipp(socket_path, "/", &req.finish(), DEFAULT_TIMEOUT)?;
    if resp.status_code == STATUS_CLIENT_NOT_FOUND {
        return Ok(Vec::new());
    }
    resp.check_status()?;

    let mut printers = Vec::new();
    for group in resp
        .groups
        .iter()
        .filter(|g| g.tag == TAG_PRINTER_ATTRIBUTES)
    {
        let Some(name) = group.get_str("printer-name") else {
            continue;
        };
        if name.is_empty() {
            continue;
        }

        let marker_names = group.get_strs("marker-names");
        let marker_colors = group.get_strs("marker-colors");
        let marker_levels = group.get_i32s("marker-levels");
        let marker_types = group.get_strs("marker-types");
        let marker_count = marker_names.len().max(marker_levels.len());
        let markers = (0..marker_count)
            .map(|i| MarkerSupply {
                name: marker_names.get(i).cloned().unwrap_or_default(),
                color: marker_colors.get(i).cloned().unwrap_or_default(),
                level: marker_levels.get(i).copied().unwrap_or(-2),
                marker_type: marker_types.get(i).cloned().unwrap_or_default(),
            })
            .collect();

        let is_default = default_name.as_deref() == Some(name.as_str());

        printers.push(PrinterInfo {
            name,
            info: group.get_str("printer-info").unwrap_or_default(),
            location: group.get_str("printer-location").unwrap_or_default(),
            make_and_model: group.get_str("printer-make-and-model").unwrap_or_default(),
            device_uri: group.get_str("device-uri").unwrap_or_default(),
            state: group
                .get_i32("printer-state")
                .map(PrinterState::from_ipp_enum)
                .unwrap_or_default(),
            state_reasons: group.get_strs("printer-state-reasons"),
            state_message: group.get_str("printer-state-message").unwrap_or_default(),
            is_default,
            is_accepting_jobs: group.get_bool("printer-is-accepting-jobs").unwrap_or(false),
            is_shared: group.get_bool("printer-is-shared").unwrap_or(false),
            markers,
        });
    }

    printers.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| a.name.cmp(&b.name))
    });

    Ok(printers)
}

pub fn get_printer_options(
    socket_path: &Path,
    printer_name: &str,
) -> Result<PrinterOptions, PrintersError> {
    let resource = format!("/printers/{printer_name}");
    let printer_uri = format!("ipp://localhost/printers/{printer_name}");

    let mut req = IppRequestBuilder::new(OP_GET_PRINTER_ATTRIBUTES, 3);
    req.write_str(VAL_URI, "printer-uri", &printer_uri);
    req.write_strs(
        VAL_KEYWORD,
        "requested-attributes",
        &[
            "media-supported",
            "media-default",
            "sides-supported",
            "sides-default",
            "print-color-mode-supported",
            "print-color-mode-default",
            "orientation-requested-supported",
            "orientation-requested-default",
            "print-quality-supported",
            "print-quality-default",
            "printer-resolution-supported",
            "printer-resolution-default",
        ],
    );

    let resp = send_ipp(socket_path, &resource, &req.finish(), DEFAULT_TIMEOUT)?;
    resp.check_status()?;

    let mut opts = PrinterOptions { printer_name: printer_name.to_string(), ..Default::default() };

    if let Some(group) = resp.groups.iter().find(|g| g.tag == TAG_PRINTER_ATTRIBUTES) {
        opts.media_supported = group.get_option_strings("media-supported");
        opts.media_default = group.get_option_default("media-default");
        opts.sides_supported = group.get_option_strings("sides-supported");
        opts.sides_default = group.get_option_default("sides-default");
        opts.color_mode_supported = group.get_option_strings("print-color-mode-supported");
        opts.color_mode_default = group.get_option_default("print-color-mode-default");
        opts.orientation_supported = group.get_option_strings("orientation-requested-supported");
        opts.orientation_default = group.get_option_default("orientation-requested-default");
        opts.quality_supported = group.get_option_strings("print-quality-supported");
        opts.quality_default = group.get_option_default("print-quality-default");
        opts.resolution_supported = group.get_option_strings("printer-resolution-supported");
        opts.resolution_default = group.get_option_default("printer-resolution-default");
    }

    Ok(opts)
}

pub fn get_jobs(socket_path: &Path) -> Result<Vec<PrintJob>, PrintersError> {
    let mut req = IppRequestBuilder::new(OP_GET_JOBS, 4);
    req.write_str(VAL_URI, "printer-uri", "ipp://localhost/");
    req.write_str(VAL_KEYWORD, "which-jobs", "not-completed");
    req.write_bool("my-jobs", false);
    req.write_strs(
        VAL_KEYWORD,
        "requested-attributes",
        &[
            "job-id",
            "job-printer-uri",
            "job-name",
            "job-originating-user-name",
            "job-state",
            "job-k-octets",
            "time-at-creation",
        ],
    );

    let resp = send_ipp(socket_path, "/", &req.finish(), DEFAULT_TIMEOUT)?;
    if resp.status_code == STATUS_CLIENT_NOT_FOUND {
        return Ok(Vec::new());
    }
    resp.check_status()?;

    let mut jobs = Vec::new();
    for group in resp.groups.iter().filter(|g| g.tag == TAG_JOB_ATTRIBUTES) {
        let Some(id) = group.get_i32("job-id") else {
            continue;
        };
        let printer_name = group
            .get_str("job-printer-uri")
            .and_then(|uri| parse_printer_name_from_uri(&uri))
            .unwrap_or_default();
        jobs.push(PrintJob {
            id,
            printer_name,
            title: group.get_str("job-name").unwrap_or_default(),
            user: group
                .get_str("job-originating-user-name")
                .unwrap_or_default(),
            state: group
                .get_i32("job-state")
                .map(JobState::from_ipp_enum)
                .unwrap_or_default(),
            size_kbytes: group.get_i32("job-k-octets").unwrap_or(0),
            created_at: i64::from(group.get_i32("time-at-creation").unwrap_or(0)),
        });
    }

    Ok(jobs)
}

pub fn get_ppds(socket_path: &Path) -> Result<Vec<PpdEntry>, PrintersError> {
    let mut req = IppRequestBuilder::new(OP_CUPS_GET_PPDS, 5);
    req.write_strs(
        VAL_KEYWORD,
        "requested-attributes",
        &["ppd-name", "ppd-make-and-model", "ppd-device-id", "ppd-natural-language"],
    );

    let resp = send_ipp(socket_path, "/", &req.finish(), PPDS_TIMEOUT)?;
    if resp.status_code == STATUS_CLIENT_NOT_FOUND {
        return Ok(Vec::new());
    }
    resp.check_status()?;

    let mut ppds = Vec::new();
    for group in resp
        .groups
        .iter()
        .filter(|g| g.tag == TAG_PRINTER_ATTRIBUTES)
    {
        let Some(name) = group.get_str("ppd-name") else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        ppds.push(PpdEntry {
            name,
            make_and_model: group.get_str("ppd-make-and-model").unwrap_or_default(),
            device_id: group.get_str("ppd-device-id").unwrap_or_default(),
            natural_language: group.get_str("ppd-natural-language").unwrap_or_default(),
        });
    }

    Ok(ppds)
}

pub fn print_test_page(socket_path: &Path, printer_name: &str) -> Result<i32, PrintersError> {
    let resource = format!("/printers/{printer_name}");
    let printer_uri = format!("ipp://localhost/printers/{printer_name}");
    let username = crate::pam::current_username();
    let (mime_type, payload) = test_page_payload(Path::new(CUPS_TESTPRINT_PATH));

    let mut req = IppRequestBuilder::new(OP_PRINT_JOB, 6);
    req.write_str(VAL_URI, "printer-uri", &printer_uri);
    req.write_str(VAL_NAME_WITHOUT_LANG, "requesting-user-name", &username);
    req.write_str(VAL_NAME_WITHOUT_LANG, "job-name", "Test Page");
    req.write_str(VAL_MIME_MEDIA_TYPE, "document-format", mime_type);

    let resp = send_ipp(socket_path, &resource, &req.finish_with_data(&payload), DEFAULT_TIMEOUT)?;
    resp.check_status()?;

    resp.groups
        .iter()
        .filter(|g| g.tag == TAG_JOB_ATTRIBUTES)
        .find_map(|g| g.get_i32("job-id"))
        .ok_or_else(|| PrintersError::Protocol("missing job-id in Print-Job response".into()))
}

pub fn test_page_payload(testprint_path: &Path) -> (&'static str, Vec<u8>) {
    if let Ok(bytes) = std::fs::read(testprint_path) {
        if !bytes.is_empty() {
            return ("application/vnd.cups-pdf-banner", bytes);
        }
    }
    ("application/pdf", EMBEDDED_TEST_PDF.to_vec())
}

pub fn parse_printer_name_from_uri(uri: &str) -> Option<String> {
    let (_, after_printers) = uri.split_once("/printers/")?;
    let segment = after_printers
        .split(['?', '#'])
        .next()?
        .trim_end_matches('/')
        .split('/')
        .next()?;
    if segment.is_empty() {
        return None;
    }
    Some(percent_decode(segment))
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn format_ipp_resolution(x: i32, y: i32, units: u8) -> String {
    let unit_str = match units {
        4 => "dpcm",
        _ => "dpi",
    };
    if x == y {
        format!("{x}{unit_str}")
    } else {
        format!("{x}x{y}{unit_str}")
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        os::unix::net::UnixListener,
        path::PathBuf,
        sync::{
            atomic::{AtomicU64, Ordering},
            Arc, Mutex,
        },
        thread,
    };

    use super::*;

    struct ResponseBuilder {
        buf: Vec<u8>,
    }

    impl ResponseBuilder {
        fn new(status_code: u16, request_id: i32) -> Self {
            let mut buf = Vec::new();
            buf.extend_from_slice(&[2, 0]);
            buf.extend_from_slice(&status_code.to_be_bytes());
            buf.extend_from_slice(&request_id.to_be_bytes());
            Self { buf }
        }

        fn begin_group(&mut self, tag: u8) {
            self.buf.push(tag);
        }

        fn write_raw_attr(&mut self, tag: u8, name: &str, value: &[u8]) {
            self.buf.push(tag);
            self.buf
                .extend_from_slice(&(name.len() as u16).to_be_bytes());
            self.buf.extend_from_slice(name.as_bytes());
            self.buf
                .extend_from_slice(&(value.len() as u16).to_be_bytes());
            self.buf.extend_from_slice(value);
        }

        fn write_str(&mut self, tag: u8, name: &str, value: &str) {
            self.write_raw_attr(tag, name, value.as_bytes());
        }

        fn write_with_lang(&mut self, tag: u8, name: &str, lang: &str, text: &str) {
            let mut v = Vec::new();
            v.extend_from_slice(&(lang.len() as u16).to_be_bytes());
            v.extend_from_slice(lang.as_bytes());
            v.extend_from_slice(&(text.len() as u16).to_be_bytes());
            v.extend_from_slice(text.as_bytes());
            self.write_raw_attr(tag, name, &v);
        }

        fn write_i32(&mut self, tag: u8, name: &str, value: i32) {
            self.write_raw_attr(tag, name, &value.to_be_bytes());
        }

        fn write_bool(&mut self, name: &str, value: bool) {
            self.write_raw_attr(VAL_BOOLEAN, name, &[u8::from(value)]);
        }

        fn write_resolution(&mut self, name: &str, x: i32, y: i32, units: u8) {
            let mut v = Vec::with_capacity(9);
            v.extend_from_slice(&x.to_be_bytes());
            v.extend_from_slice(&y.to_be_bytes());
            v.push(units);
            self.write_raw_attr(VAL_RESOLUTION, name, &v);
        }

        fn finish(mut self) -> Vec<u8> {
            self.buf.push(TAG_END_OF_ATTRIBUTES);
            self.buf
        }
    }

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(prefix: &str) -> PathBuf {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("tema-ipp-{prefix}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn read_http_request(stream: &mut UnixStream) -> (String, Vec<u8>) {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = find_header_end(&buf) {
                break pos;
            }
            let n = stream.read(&mut tmp).unwrap();
            assert!(n > 0, "EOF before headers");
            buf.extend_from_slice(&tmp[..n]);
        };
        let header_str = std::str::from_utf8(&buf[..header_end + 2])
            .unwrap()
            .to_string();
        let content_length = header_str
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("content-length") {
                    v.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        let mut body = buf[header_end + 4..].to_vec();
        while body.len() < content_length {
            let n = stream.read(&mut tmp).unwrap();
            assert!(n > 0, "EOF before body complete");
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(content_length);
        (header_str, body)
    }

    fn write_chunked_http(stream: &mut UnixStream, payload: &[u8]) {
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/ipp\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        let mid = payload.len() / 2;
        for chunk in [&payload[..mid], &payload[mid..]] {
            if chunk.is_empty() {
                continue;
            }
            let hdr = format!("{:x}\r\n", chunk.len());
            stream.write_all(hdr.as_bytes()).unwrap();
            stream.write_all(chunk).unwrap();
            stream.write_all(b"\r\n").unwrap();
        }
        stream.write_all(b"0\r\n\r\n").unwrap();
        stream.flush().unwrap();
    }

    fn write_content_length_http(stream: &mut UnixStream, payload: &[u8]) {
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/ipp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        stream.write_all(hdr.as_bytes()).unwrap();
        stream.write_all(payload).unwrap();
        stream.flush().unwrap();
    }

    #[test]
    fn ipp_request_encode_and_response_decode_round_trip() {
        let mut req = IppRequestBuilder::new(OP_CUPS_GET_PRINTERS, 42);
        req.write_strs(VAL_KEYWORD, "requested-attributes", &["printer-name", "printer-state"]);
        req.write_bool("my-jobs", true);
        req.write_i32(VAL_INTEGER, "limit", 10);
        let wire = req.finish();

        assert_eq!(&wire[0..2], &[2, 0]);
        assert_eq!(u16::from_be_bytes([wire[2], wire[3]]), OP_CUPS_GET_PRINTERS);
        assert_eq!(i32::from_be_bytes([wire[4], wire[5], wire[6], wire[7]]), 42);
        assert_eq!(*wire.last().unwrap(), TAG_END_OF_ATTRIBUTES);

        let mut rb = ResponseBuilder::new(STATUS_OK_IGNORED_OR_SUBSTITUTED, 42);
        rb.begin_group(TAG_OPERATION_ATTRIBUTES);
        rb.write_str(VAL_CHARSET, "attributes-charset", "utf-8");
        rb.write_str(VAL_NATURAL_LANGUAGE, "attributes-natural-language", "en");
        rb.write_with_lang(
            VAL_TEXT_WITH_LANG,
            "status-message",
            "en-US",
            "successful-ok-ignored-or-substituted-attributes",
        );

        rb.begin_group(TAG_UNSUPPORTED_ATTRIBUTES);
        rb.write_raw_attr(VAL_UNSUPPORTED, "bogus-attr", &[]);

        rb.begin_group(TAG_PRINTER_ATTRIBUTES);
        rb.write_with_lang(VAL_NAME_WITH_LANG, "printer-name", "en", "Office_Jet");
        rb.write_i32(VAL_ENUM, "printer-state", 4);
        rb.write_bool("printer-is-shared", true);
        rb.write_resolution("printer-resolution-default", 600, 300, 3);
        rb.write_raw_attr(VAL_NO_VALUE, "media-default", &[]);
        rb.write_raw_attr(0x34, "media-col", &[]);
        rb.write_str(0x4A, "", "media-size");
        rb.write_raw_attr(0x37, "", &[]);
        rb.write_strs_helper_compat("printer-state-reasons", &["none", "toner-low-warning"]);

        rb.begin_group(TAG_PRINTER_ATTRIBUTES);
        rb.write_str(VAL_NAME_WITHOUT_LANG, "printer-name", "Desk_Laser");
        rb.write_i32(VAL_INTEGER, "copies-default", 2);

        let decoded = IppResponse::decode(&rb.finish()).unwrap();
        assert_eq!(decoded.version, (2, 0));
        assert_eq!(decoded.status_code, STATUS_OK_IGNORED_OR_SUBSTITUTED);
        assert_eq!(decoded.request_id, 42);
        assert!(decoded.check_status().is_ok());
        assert_eq!(decoded.groups.len(), 4);
        assert_eq!(decoded.groups[1].tag, TAG_UNSUPPORTED_ATTRIBUTES);

        let p1 = &decoded.groups[2];
        assert_eq!(p1.get_str("printer-name").as_deref(), Some("Office_Jet"));
        assert_eq!(p1.get_i32("printer-state"), Some(4));
        assert_eq!(p1.get_bool("printer-is-shared"), Some(true));
        assert_eq!(p1.get_option_default("media-default"), None);
        assert_eq!(
            p1.get_option_default("printer-resolution-default")
                .as_deref(),
            Some("600x300dpi")
        );
        assert_eq!(
            p1.get_strs("printer-state-reasons"),
            vec!["none".to_string(), "toner-low-warning".to_string()]
        );
        assert!(matches!(
            p1.attrs.get("media-col").unwrap().as_slice(),
            [IppValue::Other(0x34, _), IppValue::Other(0x4A, _), IppValue::Other(0x37, _),]
        ));

        let p2 = &decoded.groups[3];
        assert_eq!(p2.get_str("printer-name").as_deref(), Some("Desk_Laser"));
        assert_eq!(p2.get_i32("copies-default"), Some(2));
    }

    impl ResponseBuilder {
        fn write_strs_helper_compat(&mut self, name: &str, values: &[&str]) {
            for (i, val) in values.iter().enumerate() {
                self.write_str(VAL_KEYWORD, if i == 0 { name } else { "" }, val);
            }
        }
    }

    #[test]
    fn ipp_decoder_rejects_truncated_and_orphan_continuation() {
        // Too short header
        assert!(matches!(
            IppResponse::decode(&[2, 0, 0, 0, 0, 0, 1]),
            Err(PrintersError::Protocol(_))
        ));

        // Attribute before group delimiter
        assert!(matches!(
            IppResponse::decode(&[
                2,
                0,
                0,
                0,
                0,
                0,
                0,
                1,
                VAL_KEYWORD,
                0,
                1,
                b'a',
                0,
                1,
                b'b',
                0x03
            ]),
            Err(PrintersError::Protocol(_))
        ));

        // Orphan continuation (name_len == 0 with no prior attribute)
        let orphan = [
            2,
            0,
            0,
            0,
            0,
            0,
            0,
            1,
            TAG_PRINTER_ATTRIBUTES,
            VAL_KEYWORD,
            0,
            0,
            0,
            1,
            b'a',
            TAG_END_OF_ATTRIBUTES,
        ];
        assert!(matches!(IppResponse::decode(&orphan), Err(PrintersError::Protocol(_))));

        // Truncated attribute value
        let truncated_val = [
            2,
            0,
            0,
            0,
            0,
            0,
            0,
            1,
            TAG_PRINTER_ATTRIBUTES,
            VAL_KEYWORD,
            0,
            4,
            b'n',
            b'a',
            b'm',
            b'e',
            0,
            10,
            b'a',
            b'b',
        ];
        assert!(matches!(IppResponse::decode(&truncated_val), Err(PrintersError::Protocol(_))));

        // Truncated with-language payload
        let bad_lang = [
            2,
            0,
            0,
            0,
            0,
            0,
            0,
            1,
            TAG_PRINTER_ATTRIBUTES,
            VAL_TEXT_WITH_LANG,
            0,
            1,
            b'x',
            0,
            3,
            0,
            5,
            b'e',
            TAG_END_OF_ATTRIBUTES,
        ];
        assert!(matches!(IppResponse::decode(&bad_lang), Err(PrintersError::Protocol(_))));

        // Missing end-of-attributes tag
        let no_end =
            [2, 0, 0, 0, 0, 0, 0, 1, TAG_OPERATION_ATTRIBUTES, VAL_CHARSET, 0, 1, b'c', 0, 1, b'u'];
        assert!(matches!(IppResponse::decode(&no_end), Err(PrintersError::Protocol(_))));
    }

    #[test]
    fn http_unix_socket_content_length_and_chunked_decoding() {
        let dir = temp_dir("mock");
        let sock_path = dir.join("cups.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let captured_headers: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let headers_clone = Arc::clone(&captured_headers);

        let handle = thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let (hdr, body) = read_http_request(&mut stream);
                headers_clone.lock().unwrap().push(hdr);

                let op_id = u16::from_be_bytes([body[2], body[3]]);
                let req_id = i32::from_be_bytes([body[4], body[5], body[6], body[7]]);

                if idx == 0 {
                    assert_eq!(op_id, OP_CUPS_GET_DEFAULT);
                    let mut rb = ResponseBuilder::new(STATUS_OK, req_id);
                    rb.begin_group(TAG_OPERATION_ATTRIBUTES);
                    rb.write_str(VAL_CHARSET, "attributes-charset", "utf-8");
                    rb.begin_group(TAG_PRINTER_ATTRIBUTES);
                    rb.write_str(VAL_NAME_WITHOUT_LANG, "printer-name", "Office_Jet");
                    write_content_length_http(&mut stream, &rb.finish());
                } else {
                    assert_eq!(op_id, OP_CUPS_GET_PRINTERS);
                    let mut rb = ResponseBuilder::new(STATUS_OK, req_id);
                    rb.begin_group(TAG_OPERATION_ATTRIBUTES);
                    rb.write_str(VAL_CHARSET, "attributes-charset", "utf-8");

                    rb.begin_group(TAG_PRINTER_ATTRIBUTES);
                    rb.write_str(VAL_NAME_WITHOUT_LANG, "printer-name", "Zebra_Label");
                    rb.write_str(VAL_TEXT_WITHOUT_LANG, "printer-info", "Zebra");
                    rb.write_i32(VAL_ENUM, "printer-state", 5);
                    rb.write_bool("printer-is-accepting-jobs", false);
                    rb.write_raw_attr(VAL_NO_VALUE, "marker-names", &[]);
                    rb.write_raw_attr(VAL_NO_VALUE, "marker-levels", &[]);

                    rb.begin_group(TAG_PRINTER_ATTRIBUTES);
                    rb.write_str(VAL_NAME_WITHOUT_LANG, "printer-name", "Office_Jet");
                    rb.write_str(VAL_TEXT_WITHOUT_LANG, "printer-info", "Office HP");
                    rb.write_str(VAL_TEXT_WITHOUT_LANG, "printer-location", "Room 101");
                    rb.write_str(VAL_TEXT_WITHOUT_LANG, "printer-make-and-model", "HP OfficeJet");
                    rb.write_str(VAL_URI, "device-uri", "ipp://printer.local/ipp/print");
                    rb.write_i32(VAL_ENUM, "printer-state", 3);
                    rb.write_str(VAL_KEYWORD, "printer-state-reasons", "none");
                    rb.write_bool("printer-is-accepting-jobs", true);
                    rb.write_bool("printer-is-shared", true);
                    rb.write_str(VAL_TEXT_WITHOUT_LANG, "marker-names", "Black");
                    rb.write_str(VAL_TEXT_WITHOUT_LANG, "", "Cyan");
                    rb.write_str(VAL_TEXT_WITHOUT_LANG, "marker-colors", "#000000");
                    rb.write_str(VAL_TEXT_WITHOUT_LANG, "", "#00FFFF");
                    rb.write_i32(VAL_INTEGER, "marker-levels", 80);
                    rb.write_i32(VAL_INTEGER, "", 45);
                    rb.write_str(VAL_KEYWORD, "marker-types", "ink-cartridge");
                    rb.write_str(VAL_KEYWORD, "", "ink-cartridge");

                    write_chunked_http(&mut stream, &rb.finish());
                }
            }
        });

        let printers = get_printers(&sock_path).unwrap();
        handle.join().unwrap();

        let headers = captured_headers.lock().unwrap();
        assert_eq!(headers.len(), 2);
        for hdr in headers.iter() {
            assert!(hdr.contains("Host: localhost\r\n"));
            assert!(hdr.contains("Connection: close\r\n"));
            assert!(hdr.contains("Content-Type: application/ipp\r\n"));
            assert!(!hdr.contains("Expect: 100-continue"));
        }

        // Default printer sorted first
        assert_eq!(printers.len(), 2);
        assert_eq!(printers[0].name, "Office_Jet");
        assert!(printers[0].is_default);
        assert!(printers[0].is_accepting_jobs);
        assert!(printers[0].is_shared);
        assert_eq!(printers[0].state, PrinterState::Idle);
        assert_eq!(
            printers[0].markers,
            vec![
                MarkerSupply {
                    name: "Black".into(),
                    color: "#000000".into(),
                    level: 80,
                    marker_type: "ink-cartridge".into(),
                },
                MarkerSupply {
                    name: "Cyan".into(),
                    color: "#00FFFF".into(),
                    level: 45,
                    marker_type: "ink-cartridge".into(),
                },
            ]
        );

        assert_eq!(printers[1].name, "Zebra_Label");
        assert!(!printers[1].is_default);
        assert_eq!(printers[1].state, PrinterState::Stopped);
        assert!(printers[1].markers.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn get_printers_and_jobs_handle_not_found_as_empty() {
        let dir = temp_dir("notfound");
        let sock_path = dir.join("cups.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let handle = thread::spawn(move || {
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let (_hdr, body) = read_http_request(&mut stream);
                let req_id = i32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                let mut rb = ResponseBuilder::new(STATUS_CLIENT_NOT_FOUND, req_id);
                rb.begin_group(TAG_OPERATION_ATTRIBUTES);
                rb.write_str(VAL_TEXT_WITHOUT_LANG, "status-message", "No destinations added.");
                write_content_length_http(&mut stream, &rb.finish());
            }
        });

        assert_eq!(get_default_printer(&sock_path).unwrap(), None);
        assert_eq!(get_printers(&sock_path).unwrap(), Vec::<PrinterInfo>::new());
        assert_eq!(get_jobs(&sock_path).unwrap(), Vec::<PrintJob>::new());
        handle.join().unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn get_printer_options_formats_enums_and_resolutions() {
        let dir = temp_dir("options");
        let sock_path = dir.join("cups.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (hdr, body) = read_http_request(&mut stream);
            assert!(hdr.starts_with("POST /printers/Laser_1 HTTP/1.1\r\n"));
            let op_id = u16::from_be_bytes([body[2], body[3]]);
            let req_id = i32::from_be_bytes([body[4], body[5], body[6], body[7]]);
            assert_eq!(op_id, OP_GET_PRINTER_ATTRIBUTES);

            let mut rb = ResponseBuilder::new(STATUS_OK, req_id);
            rb.begin_group(TAG_OPERATION_ATTRIBUTES);
            rb.write_str(VAL_CHARSET, "attributes-charset", "utf-8");

            rb.begin_group(TAG_PRINTER_ATTRIBUTES);
            rb.write_str(VAL_KEYWORD, "media-supported", "iso_a4_210x297mm");
            rb.write_str(VAL_KEYWORD, "", "na_letter_8.5x11in");
            rb.write_str(VAL_KEYWORD, "media-default", "iso_a4_210x297mm");
            rb.write_str(VAL_KEYWORD, "sides-supported", "one-sided");
            rb.write_str(VAL_KEYWORD, "", "two-sided-long-edge");
            rb.write_raw_attr(VAL_NO_VALUE, "sides-default", &[]);
            rb.write_i32(VAL_ENUM, "orientation-requested-supported", 3);
            rb.write_i32(VAL_ENUM, "", 4);
            rb.write_i32(VAL_ENUM, "orientation-requested-default", 3);
            rb.write_i32(VAL_ENUM, "print-quality-supported", 4);
            rb.write_i32(VAL_ENUM, "print-quality-default", 4);
            rb.write_resolution("printer-resolution-supported", 600, 600, 3);
            rb.write_resolution("", 600, 300, 3);
            rb.write_resolution("", 236, 236, 4);
            rb.write_resolution("printer-resolution-default", 600, 600, 3);

            write_content_length_http(&mut stream, &rb.finish());
        });

        let opts = get_printer_options(&sock_path, "Laser_1").unwrap();
        handle.join().unwrap();

        assert_eq!(opts.printer_name, "Laser_1");
        assert_eq!(opts.media_supported, vec!["iso_a4_210x297mm", "na_letter_8.5x11in"]);
        assert_eq!(opts.media_default.as_deref(), Some("iso_a4_210x297mm"));
        assert_eq!(opts.sides_default, None);
        assert_eq!(opts.orientation_supported, vec!["3", "4"]);
        assert_eq!(opts.orientation_default.as_deref(), Some("3"));
        assert_eq!(opts.quality_supported, vec!["4"]);
        assert_eq!(opts.quality_default.as_deref(), Some("4"));
        assert_eq!(opts.resolution_supported, vec!["600dpi", "600x300dpi", "236dpcm"]);
        assert_eq!(opts.resolution_default.as_deref(), Some("600dpi"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_printer_name_from_uri_extracts_and_decodes_name() {
        assert_eq!(
            parse_printer_name_from_uri("ipp://localhost:631/printers/HP_LaserJet"),
            Some("HP_LaserJet".to_string())
        );
        assert_eq!(
            parse_printer_name_from_uri("ipps://cups.local/printers/Office%20Printer%2B1/"),
            Some("Office Printer+1".to_string())
        );
        assert_eq!(
            parse_printer_name_from_uri("ipp://localhost:631/printers/Test%20Queue?wait=true#sec"),
            Some("Test Queue".to_string())
        );
        assert_eq!(parse_printer_name_from_uri("ipp://localhost:631/printers/"), None);
        assert_eq!(parse_printer_name_from_uri("ipp://localhost:631/jobs/42"), None);
        assert_eq!(parse_printer_name_from_uri("invalid-uri"), None);
    }

    #[test]
    fn test_page_payload_selects_banner_or_pdf_fallback() {
        let dir = temp_dir("testpage");
        let missing = dir.join("nonexistent-testprint");
        let (mime, bytes) = test_page_payload(&missing);
        assert_eq!(mime, "application/pdf");
        assert!(bytes.starts_with(b"%PDF-1.4\n"));
        assert!(bytes.ends_with(b"%%EOF\n"));

        let banner = dir.join("testprint");
        std::fs::write(&banner, b"#PDF-BANNER\nTemplate default-testpage.pdf\n").unwrap();
        let (mime_banner, bytes_banner) = test_page_payload(&banner);
        assert_eq!(mime_banner, "application/vnd.cups-pdf-banner");
        assert_eq!(bytes_banner, b"#PDF-BANNER\nTemplate default-testpage.pdf\n");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
