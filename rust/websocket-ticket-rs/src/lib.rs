use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
#[cfg(feature = "node")]
use napi_derive::napi;
use serde::Serialize;
#[cfg(all(
    any(windows, target_os = "linux", target_os = "macos"),
    feature = "node"
))]
mod codex_process;
pub mod codex_stdio;
pub mod dpop;
pub mod session_mac;

#[cfg_attr(feature = "node", napi(object))]
#[derive(Serialize)]
pub struct TicketFields {
    pub sid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aud: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jkt: Option<String>,
    pub iat: i64,
    pub exp: i64,
}

#[derive(Serialize)]
struct Claims {
    v: u8,
    kind: &'static str,
    #[serde(flatten)]
    fields: TicketFields,
}

pub fn encode(fields: TicketFields) -> serde_json::Result<String> {
    let claims = Claims {
        v: 1,
        kind: "websocket",
        fields,
    };
    let json = serde_json::to_vec(&claims)?;
    Ok(URL_SAFE_NO_PAD.encode(json))
}

#[cfg(feature = "node")]
#[napi]
pub fn encode_web_socket_claims(fields: TicketFields) -> napi::Result<String> {
    encode(fields).map_err(|_| napi::Error::from_reason("WebSocket claims could not be encoded"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_ticket_omits_audience_and_key_binding() {
        let encoded = encode(TicketFields {
            sid: "fixture".into(),
            aud: None,
            jkt: None,
            iat: 1780000000000,
            exp: 1780000300000,
        })
        .unwrap();
        assert_eq!(
            URL_SAFE_NO_PAD.decode(encoded).unwrap(),
            br#"{"v":1,"kind":"websocket","sid":"fixture","iat":1780000000000,"exp":1780000300000}"#,
        );
    }
}
