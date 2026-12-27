//! Minimal HTTP helpers (plain `http://`, local endpoints only).

use std::time::Duration;

use ureq::{Agent, AgentBuilder};

fn agent(timeout: Duration) -> Agent {
    AgentBuilder::new().timeout(timeout).build()
}

fn request(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
    timeout: Duration,
) -> Result<(u16, String), String> {
    let agent = agent(timeout);
    let mut request = match method {
        "GET" => agent.get(url),
        "POST" => agent.post(url),
        other => return Err(format!("unsupported method {other}")),
    };
    for (name, value) in headers {
        request = request.set(name, value);
    }
    let response = match body {
        Some(body) => request.send_string(body),
        None => request.call(),
    };
    match response {
        Ok(response) => {
            let status = response.status();
            let body = response.into_string().map_err(|err| err.to_string())?;
            Ok((status, body))
        }
        // Non-2xx answers still carry a body worth showing.
        Err(ureq::Error::Status(status, response)) => {
            let body = response.into_string().unwrap_or_default();
            Ok((status, body))
        }
        Err(err) => Err(err.to_string()),
    }
}

pub fn get(url: &str, timeout: Duration) -> Result<(u16, String), String> {
    request("GET", url, &[], None, timeout)
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn get_with_headers(
    url: &str,
    headers: &[(&str, &str)],
    timeout: Duration,
) -> Result<(u16, String), String> {
    request("GET", url, headers, None, timeout)
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn post_json(
    url: &str,
    headers: &[(&str, &str)],
    body: &str,
    timeout: Duration,
) -> Result<(u16, String), String> {
    request("POST", url, headers, Some(body), timeout)
}

/// `curl -sf <url>`: true for a 2xx/3xx answer.
pub fn get_ok(url: &str, timeout: Duration) -> bool {
    matches!(get(url, timeout), Ok((status, _)) if (200..400).contains(&status))
}
