use serde::{Deserialize, Serialize};
use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const TV_TOKEN_URL: &str = "https://www.youtube.com/o/oauth2/token";
const TV_UA: &str = "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/25.lts.30.1034943-gold (not Gecko), Unknown_TV_Unknown_0/Unknown (Unknown, Unknown)";

#[derive(Clone, Copy, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Provider {
    #[default]
    Google,
    YoutubeTv,
}

#[derive(Deserialize)]
struct Client {
    client_id: String,
    client_secret: String,
    #[serde(default)]
    provider: Provider,
}

#[derive(Deserialize)]
struct DeviceCode {
    device_code: String,
    user_code: String,
    #[serde(alias = "verification_uri")]
    verification_url: String,
    expires_in: u64,
    interval: u64,
}

#[derive(Deserialize)]
struct Token {
    access_token: String,
    expires_in: u64,
    refresh_token: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Session {
    client_id: String,
    client_secret: String,
    refresh_token: String,
    access_token: String,
    expires_at: u64,
    #[serde(default)]
    provider: Provider,
}

pub fn state_dir() -> Result<PathBuf, Box<dyn Error>> {
    Ok(std::env::var_os("XREAL_YT_STATE")
        .ok_or("Missing XREAL_YT_STATE")?
        .into())
}

pub fn private_write(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("Missing state directory"))?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    let mut file = OpenOptions::new()
        .mode(0o600)
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let result = write(&mut file)
        .and_then(|_| file.sync_all())
        .and_then(|_| fs::rename(&temp, path))
        .and_then(|_| File::open(dir)?.sync_all());
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

fn read_session(path: &Path) -> Result<Option<Session>, Box<dyn Error>> {
    match File::open(path) {
        Ok(file) => Ok(Some(serde_json::from_reader(BufReader::new(file))?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn save_session(path: &Path, session: &Session) -> io::Result<()> {
    private_write(path, |file| {
        serde_json::to_writer(&mut *file, session)?;
        file.flush()
    })
}

fn post(
    agent: &ureq::Agent,
    url: &str,
    values: &[(&str, &str)],
    provider: Provider,
) -> Result<serde_json::Value, Box<dyn Error>> {
    let request = agent.post(url).config().http_status_as_error(false).build();
    let response = match provider {
        Provider::Google => request.send_form(values.iter().copied())?,
        Provider::YoutubeTv => request
            .header("User-Agent", TV_UA)
            .header("Content-Type", "application/json")
            .send(serde_json::to_string(
                &values
                    .iter()
                    .copied()
                    .collect::<std::collections::BTreeMap<_, _>>(),
            )?)?,
    };
    let result = serde_json::from_reader(response.into_body().into_reader().take(64 * 1024))?;
    Ok(result)
}

fn now() -> Result<u64, Box<dyn Error>> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

pub fn login(agent: &ureq::Agent, portal: bool) -> Result<(), Box<dyn Error>> {
    let path = state_dir()?.join("oauth.json");
    if access_token(agent)?.is_some() {
        println!("YouTube account is already connected.");
        return Ok(());
    }

    let Client {
        client_id,
        client_secret,
        provider,
    } = match File::open(state_dir()?.join("client.json")) {
        Ok(file) => serde_json::from_reader(BufReader::new(file))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Client {
            client_id: std::env::var("XREAL_YT_CLIENT_ID")
                .map_err(|_| "Add a local OAuth client configuration")?,
            client_secret: std::env::var("XREAL_YT_CLIENT_SECRET")
                .map_err(|_| "Add a local OAuth client configuration")?,
            provider: Provider::Google,
        },
        Err(error) => return Err(error.into()),
    };
    let mut device = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut device)?;
    let device_id: String = device.iter().map(|b| format!("{b:02x}")).collect();
    let mut values = vec![("client_id", client_id.as_str())];
    let url = match provider {
        Provider::Google => {
            values.push(("scope", "https://www.googleapis.com/auth/youtube.readonly"));
            "https://oauth2.googleapis.com/device/code"
        }
        Provider::YoutubeTv => {
            values.extend([
                (
                    "scope",
                    "http://gdata.youtube.com https://www.googleapis.com/auth/youtube-paid-content",
                ),
                ("device_id", device_id.as_str()),
                ("device_model", "ytlr::"),
            ]);
            "https://www.youtube.com/o/oauth2/device/code"
        }
    };
    let code_json = post(agent, url, &values, provider)?;
    if let Some(error) = code_json.get("error").and_then(|value| value.as_str()) {
        return Err(format!("OAuth device code: {error}").into());
    }
    let code: DeviceCode = serde_json::from_value(code_json)?;
    if portal {
        println!("CODE\t{}\t{}", code.verification_url, code.user_code);
    } else {
        println!(
            "Open {} and enter code {}",
            code.verification_url, code.user_code
        );
    }

    let (token_url, code_field, grant) = match provider {
        Provider::Google => (
            TOKEN_URL,
            "device_code",
            "urn:ietf:params:oauth:grant-type:device_code",
        ),
        Provider::YoutubeTv => (
            TV_TOKEN_URL,
            "code",
            "http://oauth.net/grant_type/device/1.0",
        ),
    };

    let started = Instant::now();
    let mut interval = Duration::from_secs(code.interval.max(1));
    let lifetime = Duration::from_secs(code.expires_in);
    while interval < lifetime.saturating_sub(started.elapsed()) {
        std::thread::sleep(interval);
        let token_json = post(
            agent,
            token_url,
            &[
                ("client_id", &client_id),
                ("client_secret", &client_secret),
                (code_field, &code.device_code),
                ("grant_type", grant),
            ],
            provider,
        )?;
        match token_json.get("error").and_then(|value| value.as_str()) {
            Some("authorization_pending") => continue,
            Some("slow_down") => {
                interval = interval.saturating_add(Duration::from_secs(5));
                continue;
            }
            Some(error) => return Err(format!("OAuth login: {error}").into()),
            None => {
                let token: Token = serde_json::from_value(token_json)?;
                let session = Session {
                    client_id,
                    client_secret,
                    refresh_token: token
                        .refresh_token
                        .ok_or("OAuth server did not issue a refresh token")?,
                    access_token: token.access_token,
                    expires_at: now()?.saturating_add(token.expires_in),
                    provider,
                };
                save_session(&path, &session)?;
                println!("YouTube account connected and saved.");
                return Ok(());
            }
        }
    }

    Err("The browser code expired. Run login again.".into())
}

/// A device code handed to the on-glasses browser: it shows the code, then asks
/// `/signin/poll` every few seconds.
pub struct DeviceLogin {
    pub user_code: String,
    pub verification_url: String,
    pub expires_at: u64,
    device_code: String,
    client_id: String,
    client_secret: String,
    provider: Provider,
}

fn client_config() -> Result<Client, Box<dyn Error>> {
    Ok(match File::open(state_dir()?.join("client.json")) {
        Ok(file) => serde_json::from_reader(BufReader::new(file))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Client {
            client_id: std::env::var("XREAL_YT_CLIENT_ID")
                .map_err(|_| "Add a local OAuth client configuration")?,
            client_secret: std::env::var("XREAL_YT_CLIENT_SECRET")
                .map_err(|_| "Add a local OAuth client configuration")?,
            provider: Provider::Google,
        },
        Err(error) => return Err(error.into()),
    })
}

pub fn device_start(agent: &ureq::Agent) -> Result<DeviceLogin, Box<dyn Error>> {
    let Client { client_id, client_secret, provider } = client_config()?;
    let mut device = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut device)?;
    let device_id: String = device.iter().map(|b| format!("{b:02x}")).collect();
    let mut values = vec![("client_id", client_id.as_str())];
    let url = match provider {
        Provider::Google => {
            values.push(("scope", "https://www.googleapis.com/auth/youtube.readonly"));
            "https://oauth2.googleapis.com/device/code"
        }
        Provider::YoutubeTv => {
            values.extend([
                ("scope", "http://gdata.youtube.com https://www.googleapis.com/auth/youtube-paid-content"),
                ("device_id", device_id.as_str()),
                ("device_model", "ytlr::"),
            ]);
            "https://www.youtube.com/o/oauth2/device/code"
        }
    };
    let json = post(agent, url, &values, provider)?;
    if let Some(error) = json.get("error").and_then(|value| value.as_str()) {
        return Err(format!("OAuth device code: {error}").into());
    }
    let code: DeviceCode = serde_json::from_value(json)?;
    Ok(DeviceLogin {
        user_code: code.user_code,
        verification_url: code.verification_url,
        expires_at: now()?.saturating_add(code.expires_in),
        device_code: code.device_code,
        client_id,
        client_secret,
        provider,
    })
}

/// One poll of the token endpoint: "pending", "done" or "expired".
pub fn device_poll(agent: &ureq::Agent, login: &DeviceLogin) -> Result<&'static str, Box<dyn Error>> {
    if now()? > login.expires_at {
        return Ok("expired");
    }
    let (token_url, code_field, grant) = match login.provider {
        Provider::Google => (TOKEN_URL, "device_code", "urn:ietf:params:oauth:grant-type:device_code"),
        Provider::YoutubeTv => (TV_TOKEN_URL, "code", "http://oauth.net/grant_type/device/1.0"),
    };
    let json = post(agent, token_url, &[
        ("client_id", &login.client_id),
        ("client_secret", &login.client_secret),
        (code_field, &login.device_code),
        ("grant_type", grant),
    ], login.provider)?;
    match json.get("error").and_then(|value| value.as_str()) {
        Some("authorization_pending") | Some("slow_down") => Ok("pending"),
        Some(_) => Ok("expired"),
        None => {
            let token: Token = serde_json::from_value(json)?;
            let session = Session {
                client_id: login.client_id.clone(),
                client_secret: login.client_secret.clone(),
                refresh_token: token.refresh_token.ok_or("OAuth server did not issue a refresh token")?,
                access_token: token.access_token,
                expires_at: now()?.saturating_add(token.expires_in),
                provider: login.provider,
            };
            save_session(&state_dir()?.join("oauth.json"), &session)?;
            Ok("done")
        }
    }
}

pub struct Access {
    pub token: String,
    pub provider: Provider,
}

pub fn access_token(agent: &ureq::Agent) -> Result<Option<Access>, Box<dyn Error>> {
    access_token_inner(agent, false)
}

pub fn force_refresh(agent: &ureq::Agent) -> Result<Option<Access>, Box<dyn Error>> {
    access_token_inner(agent, true)
}

fn access_token_inner(agent: &ureq::Agent, force: bool) -> Result<Option<Access>, Box<dyn Error>> {
    let path = state_dir()?.join("oauth.json");
    let Some(mut session) = read_session(&path)? else {
        return Ok(None);
    };
    let current = now()?;
    /* Access tokens last ~1 hour. If expires_at is >2 hours in the future, the
     * system clock jumped backward after NTP sync (e.g. Jan 2027 -> Dec 2026),
     * so treat the cached token as stale and refresh immediately. */
    if !force
        && current.saturating_add(60) < session.expires_at
        && session.expires_at <= current.saturating_add(7200)
    {
        return Ok(Some(Access {
            token: session.access_token,
            provider: session.provider,
        }));
    }
    let token_json = post(
        agent,
        if session.provider == Provider::YoutubeTv {
            TV_TOKEN_URL
        } else {
            TOKEN_URL
        },
        &[
            ("client_id", &session.client_id),
            ("client_secret", &session.client_secret),
            ("refresh_token", &session.refresh_token),
            ("grant_type", "refresh_token"),
        ],
        session.provider,
    )?;
    if let Some(error) = token_json.get("error").and_then(|value| value.as_str()) {
        if error == "invalid_grant" {
            return Ok(None);
        }
        return Err(format!("OAuth token refresh: {error}").into());
    }
    let token: Token = serde_json::from_value(token_json)?;
    if let Some(refresh) = token.refresh_token {
        session.refresh_token = refresh;
    }
    session.access_token = token.access_token;
    session.expires_at = now()?.saturating_add(token.expires_in);
    save_session(&path, &session)?;
    Ok(Some(Access {
        token: session.access_token,
        provider: session.provider,
    }))
}

pub fn describe(agent: &ureq::Agent, id: &str, access: &Access) -> Result<(), Box<dyn Error>> {
    #[derive(Deserialize)]
    struct Response {
        items: Vec<Item>,
    }
    #[derive(Deserialize)]
    struct Item {
        snippet: Snippet,
    }
    #[derive(Deserialize)]
    struct Snippet {
        title: String,
        description: String,
    }

    if access.provider == Provider::YoutubeTv {
        let response = tv_request(agent, access, "player", serde_json::json!({"videoId":id}))?;
        let details = response
            .get("videoDetails")
            .ok_or("YouTube did not return video details")?;
        let title = details
            .get("title")
            .and_then(|v| v.as_str())
            .ok_or("Missing video title")?;
        println!(
            "{}\n{}",
            title,
            details
                .get("shortDescription")
                .and_then(|v| v.as_str())
                .unwrap_or("")
        );
        return Ok(());
    }
    let response = agent
        .get("https://www.googleapis.com/youtube/v3/videos")
        .header("Authorization", format!("Bearer {}", access.token))
        .query("id", id)
        .query("part", "snippet")
        .query("fields", "items(snippet(title,description))")
        .call()?;
    let response: Response =
        serde_json::from_reader(response.into_body().into_reader().take(64 * 1024))?;
    let snippet = response
        .items
        .into_iter()
        .next()
        .ok_or("This account cannot view the video")?
        .snippet;
    println!("{}\n{}", snippet.title, snippet.description);
    Ok(())
}

fn tv_request(
    agent: &ureq::Agent,
    access: &Access,
    endpoint: &str,
    mut body: serde_json::Value,
) -> Result<serde_json::Value, Box<dyn Error>> {
    const VERSION: &str = "7.20251120.13.00";
    body["context"] = serde_json::json!({"client":{
        "clientName":"TVHTML5", "clientVersion":VERSION, "hl":"en", "gl":"US"
    }});
    let response = agent
        .post(format!(
            "https://www.youtube.com/youtubei/v1/{endpoint}?prettyPrint=false"
        ))
        .header("Authorization", format!("Bearer {}", access.token))
        .header("User-Agent", TV_UA)
        .header("X-YouTube-Client-Name", "7")
        .header("X-YouTube-Client-Version", VERSION)
        .header("Origin", "https://www.youtube.com")
        .header("Content-Type", "application/json")
        .send(body.to_string())?;
    Ok(serde_json::from_reader(
        response.into_body().into_reader().take(2 * 1024 * 1024),
    )?)
}

fn collect_videos<'a>(node: &'a serde_json::Value, results: &mut Vec<(&'a str, &'a str)>) {
    if results.len() >= 8 {
        return;
    }
    match node {
        serde_json::Value::Object(fields) => {
            if let Some(video) = fields
                .get("videoRenderer")
                .or_else(|| fields.get("gridVideoRenderer"))
            {
                let title = video
                    .pointer("/title/simpleText")
                    .or_else(|| video.pointer("/title/runs/0/text"));
                if let (Some(id), Some(title)) = (
                    video.get("videoId").and_then(|v| v.as_str()),
                    title.and_then(|v| v.as_str()),
                ) && !results.iter().any(|(key, _)| *key == id)
                {
                    results.push((id, title));
                }
            }
            for value in fields.values() {
                collect_videos(value, results);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_videos(item, results);
            }
        }
        _ => {}
    }
}

/// The account's watch history, straight from the signed-in TV client, so the
/// glasses can show what was watched elsewhere without any cookie jar.
pub fn account_history(agent: &ureq::Agent, access: &Access) -> Result<(), Box<dyn Error>> {
    let mut results: Vec<(String, String)> = Vec::new();
    if access.provider == Provider::YoutubeTv {
        let data = tv_request(agent, access, "browse", serde_json::json!({"browseId":"FEhistory"}))?;
        let mut found = Vec::new();
        collect_videos(&data, &mut found);
        results.extend(
            found
                .into_iter()
                .map(|(id, title)| (id.to_string(), title.to_string())),
        );
    } else {
        let response = agent
            .get("https://www.googleapis.com/youtube/v3/playlistItems")
            .header("Authorization", format!("Bearer {}", access.token))
            .query("part", "snippet")
            .query("playlistId", "HL")
            .query("maxResults", "8")
            .query("fields", "items(snippet(title),snippet/resourceId(videoId))")
            .call()?;
        let data: serde_json::Value =
            serde_json::from_reader(response.into_body().into_reader().take(128 * 1024))?;
        if let Some(items) = data["items"].as_array() {
            results.extend(items.iter().filter_map(|item| {
                Some((
                    item.pointer("/snippet/resourceId/videoId")?.as_str()?.to_string(),
                    item.pointer("/snippet/title")?.as_str()?.to_string(),
                ))
            }));
        }
    }
    for (id, title) in results {
        if id.len() == 11 {
            println!("{id}\t{}", title.replace(['\n', '\r', '\t'], " "));
        }
    }
    Ok(())
}

pub fn search(agent: &ureq::Agent, query: &str, access: &Access) -> Result<(), Box<dyn Error>> {
    let mut results = Vec::new();
    let data = if access.provider == Provider::YoutubeTv {
        tv_request(agent, access, "search", serde_json::json!({"query":query}))?
    } else {
        let response = agent
            .get("https://www.googleapis.com/youtube/v3/search")
            .header("Authorization", format!("Bearer {}", access.token))
            .query("part", "snippet")
            .query("type", "video")
            .query("maxResults", "8")
            .query("q", query)
            .query("fields", "items(id(videoId),snippet(title))")
            .call()?;
        serde_json::from_reader(response.into_body().into_reader().take(128 * 1024))?
    };
    if access.provider == Provider::YoutubeTv {
        collect_videos(&data, &mut results);
    } else if let Some(items) = data["items"].as_array() {
        results.extend(items.iter().filter_map(|item| {
            Some((
                item.pointer("/id/videoId")?.as_str()?,
                item.pointer("/snippet/title")?.as_str()?,
            ))
        }));
    }
    for (id, title) in results {
        if id.len() == 11
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            println!("{id}\t{}", title.replace(['\n', '\r', '\t'], " "));
        }
    }
    Ok(())
}
