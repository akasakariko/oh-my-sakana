//! Opt-in, transport-only ACP v1 preview. No provider or session is opened.
use serde_json::{json, Value};
use std::io::{self, BufRead, Read, Write};

// A handshake is small. This is an implementation limit, not an ACP constant.
const MAX_FRAME: usize = 64 * 1024;

pub(super) fn run() -> io::Result<()> {
    serve(io::stdin().lock(), io::stdout().lock())
}

fn serve(mut input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    let mut initialized = false;
    let mut frame = Vec::new();
    loop {
        frame.clear();
        let read = (&mut input)
            .take((MAX_FRAME + 1) as u64)
            .read_until(b'\n', &mut frame)?;
        if read == 0 {
            return Ok(());
        }
        if read > MAX_FRAME || frame.last() != Some(&b'\n') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ACP input exceeds the frame limit or is missing its delimiter",
            ));
        }
        if let Some(reply) = handle(&frame, &mut initialized) {
            serde_json::to_writer(&mut output, &reply)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn handle(frame: &[u8], initialized: &mut bool) -> Option<Value> {
    let Ok(value) = serde_json::from_slice::<Value>(frame) else {
        return Some(error(&Value::Null, -32700, "Parse error"));
    };
    // Malformed envelopes can still have a detectable request id. Correlate
    // the error without changing the parse-error or notification behavior.
    let raw_id = value.get("id");
    let id = raw_id.filter(|v| v.is_string() || v.is_i64() || v.is_u64() || v.is_null());
    let invalid = || Some(error(id.unwrap_or(&Value::Null), -32600, "Invalid Request"));
    if value["jsonrpc"] != "2.0" || (raw_id.is_some() && id.is_none()) {
        return invalid();
    }

    let Some(method) = value.get("method") else {
        // This prototype never issues requests to a client. Responses have
        // no pending request to fulfill and must not cause a response loop.
        if id.is_some() && (value.get("result").is_some() ^ value.get("error").is_some()) {
            return None;
        }
        return invalid();
    };
    let Some(method) = method.as_str() else {
        return invalid();
    };
    if value.get("result").is_some() || value.get("error").is_some() {
        return invalid();
    }
    let id = id?; // Notifications do not change handshake state or receive replies.
    let params = &value["params"];
    if value.get("params").is_some() && !(params.is_object() || params.is_array()) {
        return Some(error(id, -32602, "Invalid params"));
    }
    if method != "initialize" {
        return Some(if *initialized {
            error(id, -32601, "Method not found in transport-only preview")
        } else {
            error(id, -32000, "Initialize the connection first")
        });
    }
    if *initialized {
        return Some(error(id, -32600, "Connection already initialized"));
    }
    if params["protocolVersion"].as_u64().is_none()
        || params
            .get("clientCapabilities")
            .is_some_and(|v| !v.is_object())
    {
        return Some(error(id, -32602, "Invalid initialize parameters"));
    }
    *initialized = true;
    // Return our own version when the client requests a different one.
    Some(json!({"jsonrpc":"2.0","id":id,"result":{
        "protocolVersion":1,"agentCapabilities":{},"authMethods":[],
        "agentInfo":{"name":"oms-transport-preview","version":crate::update::VERSION}
    }}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exchange(input: &[u8]) -> Vec<Value> {
        let mut out = Vec::new();
        serve(input, &mut out).unwrap();
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn invalid_input_does_not_pollute_handshake_state_or_echo_payloads() {
        let input = concat!(
            "[]\n",
            "{\"jsonrpc\":\"2.0\",\"id\":true,\"method\":\"initialize\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"private-fixture\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"session/new\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":4,\"result\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"initialize\",\"params\":{\"protocolVersion\":2}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}\n"
        );
        let replies = exchange(input.as_bytes());
        assert_eq!(replies.len(), 6);
        assert_eq!(replies[0]["error"]["code"], -32600);
        assert_eq!(replies[1]["error"]["code"], -32600);
        assert_eq!(replies[2]["error"]["code"], -32602);
        assert!(!replies[2].to_string().contains("private-fixture"));
        assert_eq!(replies[3]["error"]["code"], -32000);
        assert_eq!(replies[4]["result"]["protocolVersion"], 1);
        assert_eq!(replies[5]["error"]["code"], -32600);
        assert_eq!(exchange(&[0xff, b'\n'])[0]["error"]["code"], -32700);
    }

    #[test]
    fn incomplete_or_oversize_frames_end_connection_without_parsing_prefix() {
        for input in [b"{}".to_vec(), vec![b' '; MAX_FRAME + 1]] {
            let mut out = Vec::new();
            assert_eq!(
                serve(input.as_slice(), &mut out).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert!(out.is_empty());
        }
    }
}
