//! One request, and its answer held to the contract.

use std::time::Duration;

use emerald_fetch::{InternalFetcher, Method, Response};
use serde_json::Value;

use crate::contract::Contract;

/// No answer the checks read is near this; a server that ignores a Range must
/// not send a whole film.
const MOST: usize = 8 << 20;

/// Why a check did not pass.
#[derive(Debug)]
pub enum Miss {
    Fail(String),
    Skip(String),
    Absent(String),
}

impl From<String> for Miss {
    fn from(why: String) -> Miss {
        Miss::Fail(why)
    }
}

pub fn fail<T>(why: impl Into<String>) -> Result<T, Miss> {
    Err(Miss::Fail(why.into()))
}

/// How a request proves who sends it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum As {
    Member,
    Nobody,
    /// A bearer no server issued.
    Stranger,
}

pub struct Reply {
    pub status: u16,
    pub content_range: Option<String>,
    pub bytes: Vec<u8>,
}

impl Reply {
    pub fn json(&self) -> Result<Value, Miss> {
        serde_json::from_slice(&self.bytes)
            .map_err(|_| Miss::Fail(format!("status {} without a JSON body", self.status)))
    }
}

/// An operation of the contract with its path filled in.
pub struct Call<'a> {
    pub method: &'a str,
    /// The path as the contract writes it.
    pub template: &'a str,
    /// The path to ask, with any query.
    pub path: String,
    pub body: Option<Value>,
    pub by: As,
}

impl<'a> Call<'a> {
    pub fn get(template: &'a str) -> Call<'a> {
        Call::new("GET", template)
    }

    pub fn post(template: &'a str, body: Value) -> Call<'a> {
        let mut call = Call::new("POST", template);
        call.body = Some(body);
        call
    }

    pub fn new(method: &'a str, template: &'a str) -> Call<'a> {
        Call {
            method,
            template,
            path: template.to_string(),
            body: None,
            by: As::Member,
        }
    }

    /// Fill `{name}`.
    pub fn with(mut self, name: &str, value: impl ToString) -> Call<'a> {
        self.path = self
            .path
            .replace(&format!("{{{name}}}"), &value.to_string());
        self
    }

    pub fn query(mut self, query: &str) -> Call<'a> {
        self.path = format!("{}?{query}", self.path);
        self
    }

    pub fn by(mut self, by: As) -> Call<'a> {
        self.by = by;
        self
    }
}

pub struct Wire {
    http: InternalFetcher,
    base: String,
    token: String,
    pub contract: Contract,
}

impl Wire {
    pub fn new(base: &str, token: &str) -> Result<Wire, String> {
        let base = base.trim().trim_end_matches('/').to_string();
        let http = InternalFetcher::builder()
            .origin(&base)
            .no_redirects()
            .connect_timeout(Duration::from_secs(10))
            // A conversion may take most of a minute to produce its first segment.
            .timeout(Duration::from_secs(90))
            .user_agent("emerald-conformance")
            .build()
            .map_err(|_| "cannot make an HTTP client".to_string())?;
        Ok(Wire {
            http,
            base,
            token: token.trim().to_string(),
            contract: Contract::load()?,
        })
    }

    /// Ask for a path of this server. `range`: only these first bytes.
    pub async fn raw(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        by: As,
        range: Option<usize>,
    ) -> Result<Reply, Miss> {
        // A grant must not send the member's token to another host.
        if !path.starts_with('/') || path.starts_with("//") {
            return fail("a URL in an answer does not start with a single slash");
        }
        let method = Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
        let mut request = self.http.request(method, format!("{}{path}", self.base));
        request = match by {
            As::Member => request.bearer_auth(&self.token),
            As::Stranger => request.bearer_auth("not-a-token"),
            As::Nobody => request,
        };
        if let Some(body) = body {
            request = request.json(body);
        }
        if let Some(n) = range {
            request = request.header("Range", format!("bytes=0-{}", n - 1));
        }
        // The error's own text can hold the URL, and the URL a stream token.
        let response = request
            .send()
            .await
            .map_err(|_| Miss::Fail("no answer: connection refused, reset or timed out".into()))?;
        read(response).await
    }

    /// Make a call and hold the answer to the contract: a listed status, the
    /// one expected, and a body that fits its schema.
    pub async fn call(&self, call: Call<'_>, expected: u16) -> Result<Value, Miss> {
        let what = format!("{} {}", call.method, call.template);
        let reply = self
            .raw(call.method, &call.path, call.body.as_ref(), call.by, None)
            .await
            .map_err(|m| prefix(&what, m))?;
        self.hold(&what, call.method, call.template, &reply, expected)
    }

    /// The same for an answer already in hand.
    pub fn hold(
        &self,
        what: &str,
        method: &str,
        template: &str,
        reply: &Reply,
        expected: u16,
    ) -> Result<Value, Miss> {
        if reply.status == 429 && expected != 429 {
            return Err(Miss::Skip(format!(
                "{what}: too many requests (429). Wait a minute and run again"
            )));
        }
        if reply.status != expected {
            return fail(format!(
                "{what}: status {}, expected {expected}",
                reply.status
            ));
        }
        let schema = self
            .contract
            .answer(method, template, reply.status)
            .map_err(|e| format!("{what}: {e}"))?;
        let Some(schema) = schema else {
            return Ok(Value::Null);
        };
        let body = reply.json().map_err(|m| prefix(what, m))?;
        self.contract
            .validate(schema, &body)
            .map_err(|e| format!("{what}: {e}"))?;
        Ok(body)
    }
}

fn prefix(what: &str, miss: Miss) -> Miss {
    match miss {
        Miss::Fail(why) => Miss::Fail(format!("{what}: {why}")),
        other => other,
    }
}

async fn read(mut response: Response) -> Result<Reply, Miss> {
    let status = response.status().as_u16();
    let content_range = response
        .headers()
        .get("content-range")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| Miss::Fail("the answer broke off".into()))?
    {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > MOST {
            return fail(format!("status {status} with more than {MOST} bytes"));
        }
    }
    Ok(Reply {
        status,
        content_range,
        bytes,
    })
}
