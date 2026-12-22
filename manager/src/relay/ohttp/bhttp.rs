//! Binary HTTP (RFC 9292) known-length and indeterminate-length codecs.
//! Supports header `tchar` names (including digits), known-length trailing
//! truncation (§3.6), informational 1xx responses (§3.7), and zero padding (§3.8).

const KNOWN_REQUEST: u64 = 0;
const KNOWN_RESPONSE: u64 = 1;
const INDET_REQUEST: u64 = 2;
const INDET_RESPONSE: u64 = 3;
const MAX_INT: u64 = (1 << 62) - 1;
const MAX_FIELD: usize = 16 * 1024;
const MAX_HEADERS: usize = 64 * 1024;
pub(crate) const MAX_CONTENT: usize = 5 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Field {
    pub name: String,
    pub value: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BhttpRequest {
    pub method: String,
    pub scheme: String,
    pub authority: String,
    pub path: String,
    pub headers: Vec<Field>,
    pub content: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BhttpResponse {
    pub status: u16,
    pub headers: Vec<Field>,
    pub content: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BhttpError {
    Truncated,
    Invalid,
    Oversize,
}

/// RFC 9110 §5.6.2 `tchar` restricted to lowercase ASCII for RFC 9292 field names.
fn valid_field_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name.iter().all(|&b| {
            b.is_ascii_lowercase()
                || b.is_ascii_digit()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

pub(crate) fn encode_varint(out: &mut Vec<u8>, value: u64) -> Result<(), BhttpError> {
    if value > MAX_INT {
        return Err(BhttpError::Invalid);
    }
    if value < 64 {
        out.push(value as u8);
    } else if value < 16_384 {
        out.extend_from_slice(&((value as u16) | 0x4000).to_be_bytes());
    } else if value < 1_073_741_824 {
        out.extend_from_slice(&((value as u32) | 0x8000_0000).to_be_bytes());
    } else {
        out.extend_from_slice(&(value | 0xC000_0000_0000_0000).to_be_bytes());
    }
    Ok(())
}

pub(crate) fn decode_varint(input: &mut &[u8]) -> Result<u64, BhttpError> {
    let first = *input.first().ok_or(BhttpError::Truncated)?;
    let (len, mask) = match first >> 6 {
        0 => (1, 0x3f_u64),
        1 => (2, 0x3fff),
        2 => (4, 0x3fff_ffff),
        _ => (8, 0x3fff_ffff_ffff_ffff),
    };
    if input.len() < len {
        return Err(BhttpError::Truncated);
    }
    let mut raw = 0_u64;
    for &byte in &input[..len] {
        raw = (raw << 8) | u64::from(byte);
    }
    *input = &input[len..];
    // RFC 9000 §16: senders need not use the shortest encoding.
    Ok(raw & mask)
}

fn encode_slice(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), BhttpError> {
    encode_varint(out, bytes.len() as u64)?;
    out.extend_from_slice(bytes);
    Ok(())
}

fn decode_slice<'a>(input: &mut &'a [u8], max: usize) -> Result<&'a [u8], BhttpError> {
    let len = decode_varint(input)? as usize;
    if len > max {
        return Err(BhttpError::Oversize);
    }
    if input.len() < len {
        return Err(BhttpError::Truncated);
    }
    let (head, rest) = input.split_at(len);
    *input = rest;
    Ok(head)
}

fn check_zero_padding(rest: &[u8]) -> Result<(), BhttpError> {
    if rest.iter().all(|&b| b == 0) {
        Ok(())
    } else {
        Err(BhttpError::Invalid)
    }
}

fn encode_fields(out: &mut Vec<u8>, fields: &[Field]) -> Result<(), BhttpError> {
    let mut section = Vec::new();
    for field in fields {
        let name = field.name.to_ascii_lowercase();
        if !valid_field_name(name.as_bytes()) {
            return Err(BhttpError::Invalid);
        }
        encode_slice(&mut section, name.as_bytes())?;
        encode_slice(&mut section, &field.value)?;
        if section.len() > MAX_HEADERS {
            return Err(BhttpError::Oversize);
        }
    }
    encode_slice(out, &section)
}

fn decode_fields(input: &mut &[u8]) -> Result<Vec<Field>, BhttpError> {
    let mut section = decode_slice(input, MAX_HEADERS)?;
    let mut fields = Vec::new();
    while !section.is_empty() {
        let name = decode_slice(&mut section, MAX_FIELD)?;
        let value = decode_slice(&mut section, MAX_FIELD)?;
        if !valid_field_name(name) {
            return Err(BhttpError::Invalid);
        }
        let name = std::str::from_utf8(name).map_err(|_| BhttpError::Invalid)?;
        fields.push(Field {
            name: name.to_string(),
            value: value.to_vec(),
        });
    }
    Ok(fields)
}

fn decode_indet_fields(input: &mut &[u8]) -> Result<Vec<Field>, BhttpError> {
    let mut fields = Vec::new();
    let mut total = 0_usize;
    loop {
        let name = decode_slice(input, MAX_FIELD)?;
        if name.is_empty() {
            break;
        }
        let value = decode_slice(input, MAX_FIELD)?;
        if !valid_field_name(name) {
            return Err(BhttpError::Invalid);
        }
        total = total.saturating_add(name.len() + value.len());
        if total > MAX_HEADERS {
            return Err(BhttpError::Oversize);
        }
        let name = std::str::from_utf8(name).map_err(|_| BhttpError::Invalid)?;
        fields.push(Field {
            name: name.to_string(),
            value: value.to_vec(),
        });
    }
    Ok(fields)
}

fn decode_indet_content(input: &mut &[u8]) -> Result<Vec<u8>, BhttpError> {
    let mut content = Vec::new();
    loop {
        let chunk = decode_slice(input, MAX_CONTENT)?;
        if chunk.is_empty() {
            break;
        }
        if content.len().saturating_add(chunk.len()) > MAX_CONTENT {
            return Err(BhttpError::Oversize);
        }
        content.extend_from_slice(chunk);
    }
    Ok(content)
}

pub(crate) fn encode_request(req: &BhttpRequest) -> Result<Vec<u8>, BhttpError> {
    let mut out = Vec::new();
    encode_varint(&mut out, KNOWN_REQUEST)?;
    encode_slice(&mut out, req.method.as_bytes())?;
    encode_slice(&mut out, req.scheme.as_bytes())?;
    encode_slice(&mut out, req.authority.as_bytes())?;
    encode_slice(&mut out, req.path.as_bytes())?;
    encode_fields(&mut out, &req.headers)?;
    encode_slice(&mut out, &req.content)?;
    encode_fields(&mut out, &[])?;
    Ok(out)
}

pub(crate) fn decode_request(mut input: &[u8]) -> Result<BhttpRequest, BhttpError> {
    let framing = decode_varint(&mut input)?;
    match framing {
        KNOWN_REQUEST => decode_known_request(&mut input),
        INDET_REQUEST => decode_indet_request(&mut input),
        _ => Err(BhttpError::Invalid),
    }
}

fn decode_known_request(input: &mut &[u8]) -> Result<BhttpRequest, BhttpError> {
    let method = std::str::from_utf8(decode_slice(input, 32)?)
        .map_err(|_| BhttpError::Invalid)?
        .to_string();
    let scheme = std::str::from_utf8(decode_slice(input, 32)?)
        .map_err(|_| BhttpError::Invalid)?
        .to_string();
    let authority = std::str::from_utf8(decode_slice(input, 256)?)
        .map_err(|_| BhttpError::Invalid)?
        .to_string();
    let path = std::str::from_utf8(decode_slice(input, 4096)?)
        .map_err(|_| BhttpError::Invalid)?
        .to_string();
    // RFC 9292 §3.6: trailing zero-length sections may be omitted, and §3.8
    // permits trailing zero-byte padding.
    let headers = if input.is_empty() || input.iter().all(|&b| b == 0) {
        Vec::new()
    } else {
        decode_fields(input)?
    };
    let content = if input.is_empty() || input.iter().all(|&b| b == 0) {
        Vec::new()
    } else {
        decode_slice(input, MAX_CONTENT)?.to_vec()
    };
    if !input.is_empty() && !input.iter().all(|&b| b == 0) {
        let _trailers = decode_fields(input)?;
    }
    check_zero_padding(input)?;
    Ok(BhttpRequest {
        method,
        scheme,
        authority,
        path,
        headers,
        content,
    })
}

fn decode_indet_request(input: &mut &[u8]) -> Result<BhttpRequest, BhttpError> {
    let method = std::str::from_utf8(decode_slice(input, 32)?)
        .map_err(|_| BhttpError::Invalid)?
        .to_string();
    let scheme = std::str::from_utf8(decode_slice(input, 32)?)
        .map_err(|_| BhttpError::Invalid)?
        .to_string();
    let authority = std::str::from_utf8(decode_slice(input, 256)?)
        .map_err(|_| BhttpError::Invalid)?
        .to_string();
    let path = std::str::from_utf8(decode_slice(input, 4096)?)
        .map_err(|_| BhttpError::Invalid)?
        .to_string();
    let headers = decode_indet_fields(input)?;
    let content = decode_indet_content(input)?;
    let _trailers = decode_indet_fields(input)?;
    check_zero_padding(input)?;
    Ok(BhttpRequest {
        method,
        scheme,
        authority,
        path,
        headers,
        content,
    })
}

pub(crate) fn encode_response(res: &BhttpResponse) -> Result<Vec<u8>, BhttpError> {
    if !(200..=599).contains(&res.status) {
        return Err(BhttpError::Invalid);
    }
    let mut out = Vec::new();
    encode_varint(&mut out, KNOWN_RESPONSE)?;
    encode_varint(&mut out, u64::from(res.status))?;
    encode_fields(&mut out, &res.headers)?;
    encode_slice(&mut out, &res.content)?;
    encode_fields(&mut out, &[])?;
    Ok(out)
}

/// Encodes the prefix of an indeterminate-length BHTTP response (§3.2).
/// Follow with `encode_indet_chunk` calls and finish with `encode_indet_end`.
pub(crate) fn encode_indet_response_header(
    status: u16,
    headers: &[Field],
) -> Result<Vec<u8>, BhttpError> {
    if !(200..=599).contains(&status) {
        return Err(BhttpError::Invalid);
    }
    let mut out = Vec::new();
    encode_varint(&mut out, INDET_RESPONSE)?;
    encode_varint(&mut out, u64::from(status))?;
    for field in headers {
        let name = field.name.to_ascii_lowercase();
        if !valid_field_name(name.as_bytes()) {
            return Err(BhttpError::Invalid);
        }
        encode_slice(&mut out, name.as_bytes())?;
        encode_slice(&mut out, &field.value)?;
    }
    // Terminate header field section.
    encode_varint(&mut out, 0)?;
    Ok(out)
}

pub(crate) fn encode_indet_chunk(out: &mut Vec<u8>, chunk: &[u8]) -> Result<(), BhttpError> {
    if chunk.is_empty() {
        return Ok(());
    }
    encode_slice(out, chunk)
}

pub(crate) fn encode_indet_end(out: &mut Vec<u8>) -> Result<(), BhttpError> {
    // Terminate content section and empty trailers section.
    encode_varint(out, 0)?;
    encode_varint(out, 0)?;
    Ok(())
}

pub(crate) fn decode_response(mut input: &[u8]) -> Result<BhttpResponse, BhttpError> {
    let framing = decode_varint(&mut input)?;
    match framing {
        KNOWN_RESPONSE => decode_known_response(&mut input),
        INDET_RESPONSE => decode_indet_response(&mut input),
        _ => Err(BhttpError::Invalid),
    }
}

fn decode_known_response(input: &mut &[u8]) -> Result<BhttpResponse, BhttpError> {
    // RFC 9292 §3.7: zero or more 1xx informational responses may precede the final status.
    let status = loop {
        let code = u16::try_from(decode_varint(input)?).map_err(|_| BhttpError::Invalid)?;
        if (100..=199).contains(&code) {
            let _info_headers = decode_fields(input)?;
            continue;
        }
        if !(200..=599).contains(&code) {
            return Err(BhttpError::Invalid);
        }
        break code;
    };
    let headers = if input.is_empty() || input.iter().all(|&b| b == 0) {
        Vec::new()
    } else {
        decode_fields(input)?
    };
    let content = if input.is_empty() || input.iter().all(|&b| b == 0) {
        Vec::new()
    } else {
        decode_slice(input, MAX_CONTENT)?.to_vec()
    };
    if !input.is_empty() && !input.iter().all(|&b| b == 0) {
        let _trailers = decode_fields(input)?;
    }
    check_zero_padding(input)?;
    Ok(BhttpResponse {
        status,
        headers,
        content,
    })
}

fn decode_indet_response(input: &mut &[u8]) -> Result<BhttpResponse, BhttpError> {
    let status = loop {
        let code = u16::try_from(decode_varint(input)?).map_err(|_| BhttpError::Invalid)?;
        if (100..=199).contains(&code) {
            let _info_headers = decode_indet_fields(input)?;
            continue;
        }
        if !(200..=599).contains(&code) {
            return Err(BhttpError::Invalid);
        }
        break code;
    };
    let headers = decode_indet_fields(input)?;
    let content = decode_indet_content(input)?;
    let _trailers = decode_indet_fields(input)?;
    check_zero_padding(input)?;
    Ok(BhttpResponse {
        status,
        headers,
        content,
    })
}

/// Incremental decoder for an indeterminate-length BHTTP response arriving in chunks.
pub(crate) struct IndetResponseDecoder {
    buf: Vec<u8>,
    state: RespState,
    pub status: u16,
    pub headers: Vec<Field>,
    total_content: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RespState {
    Framing,
    Status,
    InfoHeaders,
    Headers,
    Content,
    Done,
}

impl IndetResponseDecoder {
    pub(crate) fn new() -> Self {
        Self {
            buf: Vec::new(),
            state: RespState::Framing,
            status: 0,
            headers: Vec::new(),
            total_content: 0,
        }
    }

    pub(crate) fn headers_ready(&self) -> bool {
        matches!(self.state, RespState::Content | RespState::Done)
    }

    /// Whether the message may end here. Empty content at the end may be left
    /// out (RFC 9292, section 3.8).
    pub(crate) fn is_complete(&self) -> bool {
        self.state == RespState::Done
            || (self.state == RespState::Content && self.total_content == 0 && self.buf.is_empty())
    }

    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Result<Vec<Vec<u8>>, BhttpError> {
        self.buf.extend_from_slice(bytes);
        let mut emitted = Vec::new();
        loop {
            let mut cursor = self.buf.as_slice();
            match self.state {
                RespState::Framing => match decode_varint(&mut cursor) {
                    Ok(INDET_RESPONSE) => {
                        let consumed = self.buf.len() - cursor.len();
                        self.buf.drain(..consumed);
                        self.state = RespState::Status;
                    }
                    Ok(_) => return Err(BhttpError::Invalid),
                    Err(BhttpError::Truncated) => break,
                    Err(e) => return Err(e),
                },
                RespState::Status => match decode_varint(&mut cursor) {
                    Ok(code) => {
                        let code = u16::try_from(code).map_err(|_| BhttpError::Invalid)?;
                        let consumed = self.buf.len() - cursor.len();
                        self.buf.drain(..consumed);
                        if (100..=199).contains(&code) {
                            self.state = RespState::InfoHeaders;
                        } else if (200..=599).contains(&code) {
                            self.status = code;
                            self.state = RespState::Headers;
                        } else {
                            return Err(BhttpError::Invalid);
                        }
                    }
                    Err(BhttpError::Truncated) => break,
                    Err(e) => return Err(e),
                },
                RespState::InfoHeaders | RespState::Headers => {
                    match decode_slice(&mut cursor, MAX_FIELD) {
                        Ok([]) => {
                            let consumed = self.buf.len() - cursor.len();
                            self.buf.drain(..consumed);
                            self.state = if self.state == RespState::InfoHeaders {
                                RespState::Status
                            } else {
                                RespState::Content
                            };
                        }
                        Ok(name) => {
                            if !valid_field_name(name) {
                                return Err(BhttpError::Invalid);
                            }
                            let value = match decode_slice(&mut cursor, MAX_FIELD) {
                                Ok(v) => v,
                                Err(BhttpError::Truncated) => break,
                                Err(e) => return Err(e),
                            };
                            if self.state == RespState::Headers {
                                let name =
                                    std::str::from_utf8(name).map_err(|_| BhttpError::Invalid)?;
                                self.headers.push(Field {
                                    name: name.to_string(),
                                    value: value.to_vec(),
                                });
                            }
                            let consumed = self.buf.len() - cursor.len();
                            self.buf.drain(..consumed);
                        }
                        Err(BhttpError::Truncated) => break,
                        Err(e) => return Err(e),
                    }
                }
                RespState::Content => match decode_slice(&mut cursor, MAX_CONTENT) {
                    Ok([]) => {
                        let consumed = self.buf.len() - cursor.len();
                        self.buf.drain(..consumed);
                        self.state = RespState::Done;
                    }
                    Ok(chunk) => {
                        self.total_content = self.total_content.saturating_add(chunk.len());
                        if self.total_content > MAX_CONTENT {
                            return Err(BhttpError::Oversize);
                        }
                        emitted.push(chunk.to_vec());
                        let consumed = self.buf.len() - cursor.len();
                        self.buf.drain(..consumed);
                    }
                    Err(BhttpError::Truncated) => break,
                    Err(e) => return Err(e),
                },
                RespState::Done => break,
            }
        }
        Ok(emitted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn known_length_request_roundtrip_and_digit_headers() {
        let req = BhttpRequest {
            method: "POST".into(),
            scheme: "https".into(),
            authority: "relay.example".into(),
            path: "/relay/v2/rpc".into(),
            headers: vec![
                Field {
                    name: "content-type".into(),
                    value: b"application/json".to_vec(),
                },
                Field {
                    name: "x-relay-v2-ts".into(),
                    value: b"12345".to_vec(),
                },
            ],
            content: b"{\"v\":1}".to_vec(),
        };
        let encoded = encode_request(&req).unwrap();
        assert_eq!(encoded[0], 0);
        assert_eq!(decode_request(&encoded).unwrap(), req);
    }

    #[test]
    fn rfc9458_minimal_request_and_response_truncation() {
        let req =
            decode_request(&hex("00034745540568747470730b6578616d706c652e636f6d012f")).unwrap();
        assert_eq!(req.method, "GET");
        assert_eq!(req.scheme, "https");
        assert_eq!(req.authority, "example.com");
        assert_eq!(req.path, "/");
        assert!(req.headers.is_empty());
        assert!(req.content.is_empty());

        // RFC 9458 Appendix A minimal response: framing=1, status=200 (0x40c8), omitted tail.
        let res = decode_response(&hex("0140c8")).unwrap();
        assert_eq!(res.status, 200);
        assert!(res.headers.is_empty());
        assert!(res.content.is_empty());

        // Trailing zero padding is allowed (§3.8), non-zero is rejected.
        let padded = hex("0140c80000000000");
        assert_eq!(decode_response(&padded).unwrap().status, 200);
        let bad_pad = hex("0140c800000001");
        assert_eq!(decode_response(&bad_pad), Err(BhttpError::Invalid));
        // Truncated content section is rejected as Truncated.
        let truncated = hex("0140c80001");
        assert_eq!(decode_response(&truncated), Err(BhttpError::Truncated));
    }

    #[test]
    fn known_response_skips_informational_1xx() {
        let mut buf = Vec::new();
        encode_varint(&mut buf, KNOWN_RESPONSE).unwrap();
        encode_varint(&mut buf, 103).unwrap();
        encode_fields(
            &mut buf,
            &[Field {
                name: "link".into(),
                value: b"</a.css>;rel=preload".to_vec(),
            }],
        )
        .unwrap();
        encode_varint(&mut buf, 200).unwrap();
        encode_fields(&mut buf, &[]).unwrap();
        encode_slice(&mut buf, b"ok").unwrap();
        encode_fields(&mut buf, &[]).unwrap();
        let res = decode_response(&buf).unwrap();
        assert_eq!(res.status, 200);
        assert_eq!(res.content, b"ok");
    }

    #[test]
    fn varint_accepts_every_encoding_length() {
        // RFC 9000 §A.1 lists 0x4025 as a valid two-byte encoding of 37.
        for wire in [
            &[0x25][..],
            &[0x40, 0x25],
            &[0x80, 0, 0, 0x25],
            &[0xc0, 0, 0, 0, 0, 0, 0, 0x25],
        ] {
            let mut input = wire;
            assert_eq!(decode_varint(&mut input), Ok(37));
            assert!(input.is_empty());
        }
        assert_eq!(decode_varint(&mut &[0x40][..]), Err(BhttpError::Truncated));
    }

    #[test]
    fn indeterminate_response_streaming_decoder() {
        let mut wire = encode_indet_response_header(
            200,
            &[Field {
                name: "x-test-1".into(),
                value: b"val".to_vec(),
            }],
        )
        .unwrap();
        encode_indet_chunk(&mut wire, b"line1\n").unwrap();
        encode_indet_chunk(&mut wire, b"line2\n").unwrap();
        encode_indet_end(&mut wire).unwrap();

        let full = decode_response(&wire).unwrap();
        assert_eq!(full.status, 200);
        assert_eq!(full.content, b"line1\nline2\n");

        // Feed byte-by-byte through the incremental decoder.
        let mut dec = IndetResponseDecoder::new();
        let mut got = Vec::new();
        for b in &wire {
            for chunk in dec.feed(&[*b]).unwrap() {
                got.extend_from_slice(&chunk);
            }
        }
        assert!(dec.headers_ready());
        assert_eq!(dec.status, 200);
        assert_eq!(dec.headers[0].name, "x-test-1");
        assert_eq!(got, b"line1\nline2\n");
    }
}
