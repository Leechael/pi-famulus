//! Binary HTTP (RFC 9292) known-length and indeterminate-length codecs.
#![allow(dead_code)]
use std::collections::HashMap;

const KNOWN_REQUEST: u64 = 0;
const KNOWN_RESPONSE: u64 = 1;
const INDET_REQUEST: u64 = 2;
const INDET_RESPONSE: u64 = 3;
const MAX_INT: u64 = (1 << 62) - 1;
const MAX_FIELD: usize = 16 * 1024;
const MAX_CONTENT: usize = 5 * 1024 * 1024;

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

pub(crate) fn encode_varint(out: &mut Vec<u8>, value: u64) -> Result<(), BhttpError> {
    if value > MAX_INT {
        return Err(BhttpError::Invalid);
    }
    if value < 64 {
        out.push(value as u8);
    } else if value < 16384 {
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
    for _ in 0..len {
        raw = (raw << 8) | u64::from(input[0]);
        *input = &input[1..];
    }
    let value = raw & mask;
    // Reject non-minimal encodings.
    let minimal = if value < 64 {
        1
    } else if value < 16384 {
        2
    } else if value < 1_073_741_824 {
        4
    } else {
        8
    };
    if minimal != len {
        return Err(BhttpError::Invalid);
    }
    Ok(value)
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

fn encode_fields(out: &mut Vec<u8>, fields: &[Field]) -> Result<(), BhttpError> {
    let mut section = Vec::new();
    for field in fields {
        if field.name.is_empty()
            || !field
                .name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b == b'-')
        {
            return Err(BhttpError::Invalid);
        }
        encode_slice(&mut section, field.name.as_bytes())?;
        encode_slice(&mut section, &field.value)?;
    }
    encode_slice(out, &section)
}

fn decode_fields(input: &mut &[u8]) -> Result<Vec<Field>, BhttpError> {
    let mut section = decode_slice(input, MAX_CONTENT)?;
    let mut fields = Vec::new();
    while !section.is_empty() {
        let name = decode_slice(&mut section, MAX_FIELD)?;
        let value = decode_slice(&mut section, MAX_FIELD)?;
        let name = std::str::from_utf8(name).map_err(|_| BhttpError::Invalid)?;
        if name.is_empty() {
            return Err(BhttpError::Invalid);
        }
        fields.push(Field {
            name: name.to_string(),
            value: value.to_vec(),
        });
    }
    Ok(fields)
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
    let headers = if input.is_empty() {
        Vec::new()
    } else {
        decode_fields(input)?
    };
    let content = if input.is_empty() {
        Vec::new()
    } else {
        decode_slice(input, MAX_CONTENT)?.to_vec()
    };
    if !input.is_empty() {
        let _trailers = decode_fields(input)?;
    }
    if !input.is_empty() {
        return Err(BhttpError::Invalid);
    }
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
    if !input.is_empty() {
        return Err(BhttpError::Invalid);
    }
    Ok(BhttpRequest {
        method,
        scheme,
        authority,
        path,
        headers,
        content,
    })
}

fn decode_indet_fields(input: &mut &[u8]) -> Result<Vec<Field>, BhttpError> {
    let mut fields = Vec::new();
    loop {
        let name = decode_slice(input, MAX_FIELD)?;
        if name.is_empty() {
            break;
        }
        let value = decode_slice(input, MAX_FIELD)?;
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

pub(crate) fn encode_response(res: &BhttpResponse) -> Result<Vec<u8>, BhttpError> {
    let mut out = Vec::new();
    encode_varint(&mut out, KNOWN_RESPONSE)?;
    encode_varint(&mut out, u64::from(res.status))?;
    encode_fields(&mut out, &res.headers)?;
    encode_slice(&mut out, &res.content)?;
    encode_fields(&mut out, &[])?;
    Ok(out)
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
    let status = u16::try_from(decode_varint(input)?).map_err(|_| BhttpError::Invalid)?;
    let headers = decode_fields(input)?;
    let content = decode_slice(input, MAX_CONTENT)?.to_vec();
    let _trailers = decode_fields(input)?;
    if !input.is_empty() {
        return Err(BhttpError::Invalid);
    }
    Ok(BhttpResponse {
        status,
        headers,
        content,
    })
}

fn decode_indet_response(input: &mut &[u8]) -> Result<BhttpResponse, BhttpError> {
    let status = u16::try_from(decode_varint(input)?).map_err(|_| BhttpError::Invalid)?;
    let headers = decode_indet_fields(input)?;
    let content = decode_indet_content(input)?;
    let _trailers = decode_indet_fields(input)?;
    if !input.is_empty() {
        return Err(BhttpError::Invalid);
    }
    Ok(BhttpResponse {
        status,
        headers,
        content,
    })
}

#[allow(dead_code)]
pub(crate) fn header_map(fields: &[Field]) -> HashMap<String, Vec<u8>> {
    fields
        .iter()
        .map(|f| (f.name.clone(), f.value.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_length_request_roundtrip() {
        let req = BhttpRequest {
            method: "POST".into(),
            scheme: "https".into(),
            authority: "relay.example".into(),
            path: "/relay/v2/rpc".into(),
            headers: vec![Field {
                name: "content-type".into(),
                value: b"application/json".to_vec(),
            }],
            content: b"{\"v\":1}".to_vec(),
        };
        let encoded = encode_request(&req).unwrap();
        assert_eq!(encoded[0], 0);
        assert_eq!(decode_request(&encoded).unwrap(), req);
    }

    #[test]
    fn known_length_response_roundtrip() {
        let res = BhttpResponse {
            status: 200,
            headers: vec![Field {
                name: "content-type".into(),
                value: b"application/json".to_vec(),
            }],
            content: b"ok".to_vec(),
        };
        let encoded = encode_response(&res).unwrap();
        assert_eq!(encoded[0], 1);
        assert_eq!(decode_response(&encoded).unwrap(), res);
    }

    #[test]
    fn varint_rejects_non_minimal() {
        let mut input: &[u8] = &[0x40, 0x05];
        assert_eq!(decode_varint(&mut input), Err(BhttpError::Invalid));
        let mut buf = Vec::new();
        encode_varint(&mut buf, 5).unwrap();
        assert_eq!(buf, vec![5]);
    }

    #[test]
    fn indeterminate_request_roundtrip_via_decoder() {
        let mut buf = Vec::new();
        encode_varint(&mut buf, INDET_REQUEST).unwrap();
        encode_slice(&mut buf, b"GET").unwrap();
        encode_slice(&mut buf, b"https").unwrap();
        encode_slice(&mut buf, b"ex").unwrap();
        encode_slice(&mut buf, b"/p").unwrap();
        encode_slice(&mut buf, b"host").unwrap();
        encode_slice(&mut buf, b"ex").unwrap();
        encode_slice(&mut buf, b"").unwrap();
        encode_slice(&mut buf, b"hi").unwrap();
        encode_slice(&mut buf, b"").unwrap();
        encode_slice(&mut buf, b"").unwrap();
        let decoded = decode_request(&buf).unwrap();
        assert_eq!(decoded.method, "GET");
        assert_eq!(decoded.content, b"hi");
        assert_eq!(decoded.headers[0].name, "host");
    }
}
