//! A read-only JSON-RPC [`AccountSource`]. It only calls `getMultipleAccounts`,
//! `getProgramAccounts`, `getSlot`, `getEpochInfo`, `getBlockTime` and
//! `getGenesisHash`; it has no way to send a transaction. Account responses are cut off
//! past a size limit rather than read whole.

use std::io::Read;
use std::time::Duration;

use base64::Engine;
use pipeline_client::{self as client, Pubkey};
use serde_json::{json, Value};
use solana_account::Account;

use crate::clone::{AccountSize, AccountSource, ClusterInfo};

/// `getMultipleAccounts` accepts at most this many addresses per call.
const MAX_ACCOUNTS_PER_CALL: usize = 100;
const ATTEMPTS: u32 = 6;
/// The most one `getMultipleAccounts` response may hold before it is cut off. A larger
/// batch is fetched again one account at a time, each within [`MAX_ACCOUNT_RESPONSE_BYTES`].
const MAX_RESPONSE_BYTES: usize = 64 << 20;
/// The most a response for one account may hold: an account holds at most 10 MiB, which
/// is under 14 MiB in base64.
const MAX_ACCOUNT_RESPONSE_BYTES: usize = 16 << 20;

/// Expands the cluster shorthands `devnet`, `mainnet`/`mainnet-beta`, `testnet` and
/// `localnet`; anything else must be an `http(s)://` URL.
pub fn cluster_url(name: &str) -> Result<String, String> {
    let url = match name {
        "devnet" | "d" => "https://api.devnet.solana.com",
        "mainnet" | "mainnet-beta" | "m" => "https://api.mainnet-beta.solana.com",
        "testnet" | "t" => "https://api.testnet.solana.com",
        "localnet" | "localhost" | "l" => "http://127.0.0.1:8899",
        url if url.starts_with("http://") || url.starts_with("https://") => url,
        other => {
            return Err(format!(
            "unknown cluster {other:?}: use devnet, mainnet, testnet, localnet or an http(s) URL"
        ))
        }
    };
    Ok(url.to_string())
}

pub struct RpcSource {
    url: String,
    http: reqwest::blocking::Client,
    /// Number of RPC requests made.
    pub requests: usize,
    /// The highest slot any account read was served at. Later reads ask for at least
    /// this slot (`minContextSlot`), so the clone never mixes in older state; it can
    /// still span a few slots, which this and `ClusterInfo::slot` bound.
    pub highest_slot: u64,
}

impl RpcSource {
    pub fn new(url: &str) -> Result<Self, String> {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(RpcSource {
            url: url.to_string(),
            http,
            requests: 0,
            highest_slot: 0,
        })
    }

    /// One JSON-RPC call, retried with backoff on rate limits and transport errors.
    fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.call_limited(method, params, usize::MAX)
            .map_err(|error| error.to_string())
    }

    /// [`RpcSource::call`], failing with [`CallError::TooLarge`] as soon as the response
    /// passes `max_bytes`, without reading the rest.
    fn call_limited(
        &mut self,
        method: &str,
        params: Value,
        max_bytes: usize,
    ) -> Result<Value, CallError> {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let mut delay = Duration::from_millis(500);
        let mut last_error = String::new();
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(delay);
                delay *= 2;
            }
            self.requests += 1;
            let response = match self.http.post(&self.url).json(&body).send() {
                Ok(response) => response,
                Err(error) => {
                    // Without the URL: RPC URLs often carry an API key.
                    last_error = error.without_url().to_string();
                    continue;
                }
            };
            let status = response.status();
            if status.as_u16() == 429 || status.is_server_error() {
                last_error = format!("HTTP {status}");
                continue;
            }
            let mut bytes = vec![];
            let limit = u64::try_from(max_bytes)
                .unwrap_or(u64::MAX)
                .saturating_add(1);
            if let Err(error) = response.take(limit).read_to_end(&mut bytes) {
                last_error = format!("reading the response: {error}");
                continue;
            }
            if bytes.len() > max_bytes {
                return Err(CallError::TooLarge);
            }
            let value: Value = serde_json::from_slice(&bytes)
                .map_err(|e| CallError::Other(format!("{method}: unreadable response: {e}")))?;
            if let Some(error) = value.get("error") {
                return Err(CallError::Other(format!("{method}: {error}")));
            }
            return value
                .get("result")
                .cloned()
                .ok_or_else(|| CallError::Other(format!("{method}: response has no result")));
        }
        Err(CallError::Other(format!("{method}: {last_error}")))
    }

    /// The data length of the account at `key`, downloaded with a response limit for
    /// `max_bytes` of data; `usize::MAX` if it holds more, 0 if it is gone.
    fn downloaded_len(&mut self, key: &Pubkey, max_bytes: usize) -> Result<usize, String> {
        // Base64 takes 4 bytes for every 3, plus the JSON around it.
        let limit = max_bytes.saturating_mul(4) / 3 + 4096;
        match self.multiple_accounts(&[*key], json!({}), limit.min(MAX_ACCOUNT_RESPONSE_BYTES)) {
            Ok(values) => Ok(values
                .first()
                .map(parse_account)
                .transpose()?
                .flatten()
                .map_or(0, |account| account.data.len())),
            Err(CallError::TooLarge) => Ok(usize::MAX),
            Err(error) => Err(error.to_string()),
        }
    }

    /// `getMultipleAccounts` for at most [`MAX_ACCOUNTS_PER_CALL`] addresses, with
    /// `config` added to the usual settings, as parsed results. Fails with
    /// [`CallError::TooLarge`] if the response passes `max_bytes`.
    fn multiple_accounts(
        &mut self,
        keys: &[Pubkey],
        extra_config: Value,
        max_bytes: usize,
    ) -> Result<Vec<Value>, CallError> {
        let addresses: Vec<String> = keys.iter().map(|k| k.to_string()).collect();
        let mut config = json!({ "encoding": "base64", "commitment": "confirmed" });
        if self.highest_slot > 0 {
            config["minContextSlot"] = json!(self.highest_slot);
        }
        if let (Some(config), Some(extra)) = (config.as_object_mut(), extra_config.as_object()) {
            config.extend(extra.clone());
        }
        let result =
            self.call_limited("getMultipleAccounts", json!([addresses, config]), max_bytes)?;
        if let Some(slot) = result["context"]["slot"].as_u64() {
            self.highest_slot = self.highest_slot.max(slot);
        }
        let values = result["value"]
            .as_array()
            .ok_or_else(|| CallError::Other("getMultipleAccounts: expected a list".into()))?;
        if values.len() != keys.len() {
            return Err(CallError::Other(
                "getMultipleAccounts: wrong number of accounts".into(),
            ));
        }
        Ok(values.clone())
    }

    /// Every Market account the router has recorded, by address.
    pub fn markets(&mut self) -> Result<Vec<(Pubkey, client::Market)>, String> {
        let discriminator = base64::engine::general_purpose::STANDARD
            .encode(client::account_discriminator("Market"));
        let result = self.call(
            "getProgramAccounts",
            json!([
                client::PROGRAM_ID.to_string(),
                {
                    "encoding": "base64",
                    "commitment": "confirmed",
                    "filters": [{ "memcmp": { "offset": 0, "bytes": discriminator, "encoding": "base64" } }],
                }
            ]),
        )?;
        let entries = result
            .as_array()
            .ok_or("getProgramAccounts: expected a list")?;
        let mut markets = vec![];
        for entry in entries {
            let address: Pubkey = entry["pubkey"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .ok_or("getProgramAccounts: bad address")?;
            if let Some(account) = parse_account(&entry["account"])? {
                if let Some(market) = client::decode_market(&account.data) {
                    markets.push((address, market));
                }
            }
        }
        Ok(markets)
    }
}

impl AccountSource for RpcSource {
    /// Accounts in batches, each response at most [`MAX_RESPONSE_BYTES`]; a batch over
    /// that is fetched again one account at a time.
    fn get_accounts(&mut self, keys: &[Pubkey]) -> Result<Vec<Option<Account>>, String> {
        let mut accounts = Vec::with_capacity(keys.len());
        for chunk in keys.chunks(MAX_ACCOUNTS_PER_CALL) {
            let values = match self.multiple_accounts(chunk, json!({}), MAX_RESPONSE_BYTES) {
                Ok(values) => values,
                Err(CallError::TooLarge) => {
                    let mut values = vec![];
                    for key in chunk {
                        let value = self
                            .multiple_accounts(&[*key], json!({}), MAX_ACCOUNT_RESPONSE_BYTES)
                            .map_err(|error| format!("account {key}: {error}"))?;
                        values.extend(value);
                    }
                    values
                }
                Err(error) => return Err(error.to_string()),
            };
            for value in &values {
                accounts.push(parse_account(value)?);
            }
        }
        Ok(accounts)
    }

    /// Sizes from `space`, with none of the data (`dataSlice` of length 0). An RPC that
    /// doesn't report `space` gets the account downloaded instead, its response at most
    /// what `max_download` bytes take in base64; one over that is reported as
    /// `usize::MAX`.
    fn account_sizes(
        &mut self,
        keys: &[Pubkey],
        max_download: usize,
    ) -> Result<Vec<Option<AccountSize>>, String> {
        let mut sizes = Vec::with_capacity(keys.len());
        for chunk in keys.chunks(MAX_ACCOUNTS_PER_CALL) {
            let values = self
                .multiple_accounts(
                    chunk,
                    json!({ "dataSlice": { "offset": 0, "length": 0 } }),
                    MAX_RESPONSE_BYTES,
                )
                .map_err(|error| error.to_string())?;
            for (key, value) in chunk.iter().zip(&values) {
                if value.is_null() {
                    sizes.push(None);
                    continue;
                }
                let owner: Pubkey = value["owner"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    .ok_or("getMultipleAccounts: account has no owner")?;
                let len = match value["space"].as_u64() {
                    Some(space) => usize::try_from(space).unwrap_or(usize::MAX),
                    None => self.downloaded_len(key, max_download)?,
                };
                sizes.push(Some(AccountSize {
                    len,
                    executable: value["executable"].as_bool().unwrap_or(false),
                    owner,
                }));
            }
        }
        Ok(sizes)
    }

    fn cluster_info(&mut self) -> Result<ClusterInfo, String> {
        let slot = self
            .call("getSlot", json!([{ "commitment": "confirmed" }]))?
            .as_u64()
            .ok_or("getSlot: expected a number")?;
        // Account reads start from here.
        self.highest_slot = self.highest_slot.max(slot);
        let epoch = self.call("getEpochInfo", json!([{ "commitment": "confirmed" }]))?["epoch"]
            .as_u64()
            .ok_or("getEpochInfo: no epoch")?;
        // Recent slots may not have a block time yet; fall back to the local clock.
        let unix_timestamp = self
            .call("getBlockTime", json!([slot]))
            .ok()
            .and_then(|v| v.as_i64())
            .unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs() as i64)
            });
        let genesis_hash = self
            .call("getGenesisHash", json!([]))
            .ok()
            .and_then(|v| v.as_str().map(str::to_string));
        Ok(ClusterInfo {
            slot,
            epoch,
            unix_timestamp,
            genesis_hash,
        })
    }
}

/// Why an RPC call failed.
#[derive(Debug)]
enum CallError {
    /// The response passed the caller's size limit.
    TooLarge,
    Other(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::TooLarge => write!(f, "the RPC response is over the size limit"),
            CallError::Other(error) => f.write_str(error),
        }
    }
}

fn parse_account(value: &Value) -> Result<Option<Account>, String> {
    if value.is_null() {
        return Ok(None);
    }
    let data = value["data"][0]
        .as_str()
        .ok_or("account has no base64 data")?;
    let data = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| format!("account data is not base64: {e}"))?;
    let owner: Pubkey = value["owner"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .ok_or("account has no owner")?;
    Ok(Some(Account {
        lamports: value["lamports"]
            .as_u64()
            .ok_or("account has no lamports")?,
        data,
        owner,
        executable: value["executable"].as_bool().unwrap_or(false),
        rent_epoch: value["rentEpoch"].as_u64().unwrap_or(0),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rpc_accounts() {
        let value = json!({
            "lamports": 1_461_600,
            "owner": client::TOKEN_PROGRAM_ID.to_string(),
            "data": [base64::engine::general_purpose::STANDARD.encode([1u8, 2, 3]), "base64"],
            "executable": false,
            "rentEpoch": u64::MAX,
            "space": 3,
        });
        let account = parse_account(&value).unwrap().unwrap();
        assert_eq!(account.data, vec![1, 2, 3]);
        assert_eq!(account.owner, client::TOKEN_PROGRAM_ID);
        assert_eq!(account.rent_epoch, u64::MAX);
        assert_eq!(parse_account(&Value::Null).unwrap(), None);
    }

    /// Serves `bodies` as JSON responses, one per request, on a local port.
    fn serve(bodies: Vec<String>) -> String {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for body in bodies {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut request = vec![0; length];
                reader.read_exact(&mut request).unwrap();
                let mut stream = reader.into_inner();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        url
    }

    /// A response over the caller's limit is cut off and reported, not read whole.
    #[test]
    fn responses_over_the_limit_are_refused() {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "result": "x".repeat(10_000) }).to_string();
        let mut source = RpcSource::new(&serve(vec![body.clone(), body])).unwrap();
        assert!(matches!(
            source.call_limited("getSlot", json!([]), 1_000),
            Err(CallError::TooLarge)
        ));
        assert!(source.call_limited("getSlot", json!([]), 20_000).is_ok());
    }

    /// Sizes come from `space`, with no data downloaded; without `space` the account is
    /// downloaded within the limit, and one over it is reported as too large.
    #[test]
    fn account_sizes_come_from_space() {
        let token = client::TOKEN_PROGRAM_ID.to_string();
        let account = |data: &[u8], executable: bool, space: Option<usize>| {
            let mut value = json!({
                "lamports": 1, "owner": token, "executable": executable, "rentEpoch": 0,
                "data": [base64::engine::general_purpose::STANDARD.encode(data), "base64"],
            });
            if let Some(space) = space {
                value["space"] = json!(space);
            }
            value
        };
        let response = |values: Vec<Value>| {
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": { "context": { "slot": 5 }, "value": values },
            })
            .to_string()
        };
        let bodies = vec![
            // The sizes: two with `space`, one missing, one without `space` twice.
            response(vec![
                account(&[], false, Some(165)),
                Value::Null,
                account(&[], true, Some(36)),
                account(&[], false, None),
                account(&[], false, None),
            ]),
            // The two without `space`, downloaded: one within the limit, one over it.
            response(vec![account(&[7; 300], false, None)]),
            response(vec![account(&[7; 100_000], false, None)]),
        ];
        let mut source = RpcSource::new(&serve(bodies)).unwrap();
        let keys: Vec<Pubkey> = (0..5).map(|_| Pubkey::new_unique()).collect();
        let size = |len, executable| {
            Some(AccountSize {
                len,
                executable,
                owner: client::TOKEN_PROGRAM_ID,
            })
        };
        assert_eq!(
            source.account_sizes(&keys, 1_000).unwrap(),
            vec![
                size(165, false),
                None,
                size(36, true),
                size(300, false),
                size(usize::MAX, false),
            ]
        );
    }

    #[test]
    fn transport_errors_do_not_reveal_the_url() {
        let mut source = RpcSource::new("http://127.0.0.1:1/?api-key=secret-key").unwrap();
        let error = source.cluster_info().unwrap_err();
        assert!(!error.contains("secret-key"), "{error}");
    }

    #[test]
    fn cluster_shorthands() {
        assert_eq!(
            cluster_url("devnet").unwrap(),
            "https://api.devnet.solana.com"
        );
        assert_eq!(cluster_url("http://x:1").unwrap(), "http://x:1");
        assert!(cluster_url("nonsense").is_err());
    }
}
