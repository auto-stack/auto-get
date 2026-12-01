use crate::hls::{self, Error};
use crate::segments::OriginBudget;
use reqwest::header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_RANGE, IF_NONE_MATCH, LOCATION};
use reqwest::{redirect, Response, StatusCode};
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;
use tokio::sync::OwnedSemaphorePermit;
use url::{Host, Url};

pub struct Reply {
    pub response: Response,
    _permits: (OwnedSemaphorePermit, OwnedSemaphorePermit),
}

const NETWORK: Error = Error("hls_network", "HLS resource could not be fetched");
const POLICY: Error = Error(
    "hls_network_policy",
    "HLS resource is outside the allowed network",
);

pub fn network_error() -> Error {
    NETWORK
}

fn public_ip(ip: IpAddr, fixture_loopback: bool) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            if fixture_loopback && a == 127 {
                return true;
            }
            !matches!(
                (a, b, c),
                (0 | 127 | 224..=255, _, _)
                    | (100, 64..=127, _)
                    | (192, 0, 0 | 2)
                    | (192, 88, 99)
                    | (198, 18 | 19, _)
                    | (198, 51, 100)
                    | (203, 0, 113)
            ) && !ip.is_private()
                && !ip.is_link_local()
                && ip != Ipv4Addr::BROADCAST
        }
        IpAddr::V6(ip) => {
            if fixture_loopback && ip.is_loopback() {
                return true;
            }
            let segments = ip.segments();
            // Global unicast only. Reject IPv4-mapped, ULA, link-local,
            // 6to4, Teredo/other protocol space, and documentation prefixes.
            segments[0] & 0xe000 == 0x2000
                && segments[0] != 0x2002
                && !(segments[0] == 0x2001 && (segments[1] < 0x0200 || segments[1] == 0x0db8))
                && segments[0] != 0x3fff
        }
    }
}

async fn pinned_client(url: &Url, fixture_loopback: bool) -> Result<reqwest::Client, Error> {
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(40));
    match url.host().ok_or(POLICY)? {
        Host::Domain(domain) => {
            let port = url.port_or_known_default().ok_or(POLICY)?;
            let addrs: Vec<_> = tokio::time::timeout(
                Duration::from_secs(5),
                tokio::net::lookup_host((domain, port)),
            )
            .await
            .map_err(|_| NETWORK)?
            .map_err(|_| NETWORK)?
            .collect();
            if addrs.is_empty()
                || addrs.len() > 64
                || addrs
                    .iter()
                    .any(|addr| !public_ip(addr.ip(), fixture_loopback))
            {
                return Err(POLICY);
            }
            builder = builder.resolve_to_addrs(domain, &addrs);
        }
        Host::Ipv4(ip) if public_ip(ip.into(), fixture_loopback) => {}
        Host::Ipv6(ip) if public_ip(ip.into(), fixture_loopback) => {}
        _ => return Err(POLICY),
    }
    builder.build().map_err(|_| NETWORK)
}

pub async fn fetch(
    mut url: Url,
    validator: Option<(&str, &str)>,
    budget: &OriginBudget,
    fixture_loopback: bool,
) -> Result<Reply, Error> {
    for redirects in 0..=4 {
        let permits = budget.acquire(&url.origin().ascii_serialization()).await;
        let client = pinned_client(&url, fixture_loopback).await?;
        let mut req = client.get(url.clone()).header(ACCEPT_ENCODING, "identity");
        let conditional = validator.filter(|(resource, _)| *resource == url.as_str());
        if let Some((_, etag)) = conditional {
            req = req.header(IF_NONE_MATCH, etag);
        }
        let response = req.send().await.map_err(|_| NETWORK)?;
        let status = response.status();
        if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            if redirects == 4 {
                return Err(POLICY);
            }
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or(POLICY)?;
            if location.chars().any(|c| c.is_control() || c == '\\') {
                return Err(POLICY);
            }
            let target = url.join(location).map_err(|_| POLICY)?;
            if url.scheme() == "https" && target.scheme() != "https" {
                return Err(POLICY);
            }
            url = hls::url(target.as_str())?;
            continue;
        }
        if status == StatusCode::NOT_MODIFIED && conditional.is_some() {
            return Ok(Reply {
                response,
                _permits: permits,
            });
        }
        if status != StatusCode::OK || response.headers().contains_key(CONTENT_RANGE) {
            return Err(NETWORK);
        }
        if response
            .headers()
            .get(CONTENT_ENCODING)
            .is_some_and(|value| value != "identity")
        {
            return Err(NETWORK);
        }
        return Ok(Reply {
            response,
            _permits: permits,
        });
    }
    Err(POLICY)
}

pub async fn manifest(
    url: Url,
    budget: &OriginBudget,
    loopback: bool,
) -> Result<(Url, String), Error> {
    let mut reply = fetch(url, None, budget, loopback).await?;
    let final_url = reply.response.url().clone();
    let declared = reply.response.content_length();
    if declared.is_some_and(|size| size > hls::MANIFEST_LIMIT as u64) {
        return Err(Error::limit());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = reply.response.chunk().await.map_err(|_| NETWORK)? {
        if bytes.len() + chunk.len() > hls::MANIFEST_LIMIT {
            return Err(Error::limit());
        }
        bytes.extend_from_slice(&chunk);
    }
    if declared.is_some_and(|size| size != bytes.len() as u64) {
        return Err(NETWORK);
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| Error("hls_invalid_manifest", "HLS playlist is not valid UTF-8"))?;
    Ok((final_url, text))
}
