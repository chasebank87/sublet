//! Sends a message to ntfy after cleanup.

use crate::{
    run,
    store::{self, Deleted, Store},
    text,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::PathBuf,
    process::Command,
    time::Duration,
};

const SERVER: &str = "https://ntfy.sh";
const LIMIT: Duration = Duration::from_secs(12);
const MAX_NAMES: usize = 5;

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ntfy: Option<Ntfy>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ntfy {
    server: String,
    topic: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token: Option<String>,
    /// Also send project and lease names.
    #[serde(default)]
    names: bool,
}

impl Ntfy {
    fn check(&self) -> Result<()> {
        let host = match self.server.split_once("://") {
            Some(("https", host)) => host,
            Some(("http", host)) => {
                ensure!(
                    ["localhost", "127.0.0.1", "[::1]"]
                        .iter()
                        .any(|local| host == *local
                            || host
                                .strip_prefix(local)
                                .and_then(|rest| rest.strip_prefix(':'))
                                .is_some_and(|port| port.parse::<u16>().is_ok())),
                    "use https, or http only for this computer"
                );
                host
            }
            _ => bail!("the server must start with https://"),
        };
        ensure!(
            (1..=253).contains(&host.len())
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric()
                        || matches!(b, b'-' | b'.' | b':' | b'[' | b']')),
            "the server must be a host, such as {SERVER}"
        );
        ensure!(
            (1..=64).contains(&self.topic.len())
                && self
                    .topic
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
            "a topic must have 1 to 64 letters, digits, - or _"
        );
        ensure!(
            self.token.as_ref().is_none_or(
                |t| (1..=512).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_graphic())
            ),
            "the token must be one line without spaces"
        );
        Ok(())
    }

    /// Hides the token and topic, which are secret.
    fn redact(&self, text: &str) -> String {
        let mut text = text.replace(&self.topic, "***");
        if let Some(token) = &self.token {
            text = text.replace(token, "***");
        }
        text
    }

    fn send(&self, message: &str) -> Result<()> {
        self.check()?;
        self.post(&mut Command::new("/usr/bin/curl"), &self.request(message))
    }

    /// The request, as a curl configuration.
    fn request(&self, message: &str) -> String {
        let body = serde_json::json!({
            "topic": self.topic,
            "title": "Sublet",
            "message": message,
        })
        .to_string();
        // The topic and token go through standard input, because other
        // processes can see arguments.
        let mut config = format!(
            "url = {}\nheader = \"Content-Type: application/json\"\ndata-raw = {}\n",
            quote(&self.server),
            quote(&body)
        );
        if let Some(token) = &self.token {
            let header = quote(&format!("Authorization: Bearer {token}"));
            config.push_str(&format!("header = {header}\n"));
        }
        if self.server.starts_with("http:") {
            // A proxy would take the message off this computer.
            config.push_str("noproxy = \"*\"\n");
        }
        config
    }

    fn post(&self, curl: &mut Command, config: &str) -> Result<()> {
        let output = run::output(
            curl.args([
                "-q",
                "--silent",
                "--show-error",
                "--globoff",
                "--proto",
                "=http,https",
                "--connect-timeout",
                "3",
                "--max-time",
                "10",
                "--output",
                "/dev/null",
                "--write-out",
                "%{http_code}",
                "--config",
                "-",
            ]),
            config.as_bytes(),
            LIMIT,
        )?;
        let error = String::from_utf8_lossy(&output.stderr);
        ensure!(output.status.success(), "{}", self.redact(error.trim()));
        let code = String::from_utf8_lossy(&output.stdout);
        // Redirects are not followed, so they are failures too.
        ensure!(
            code.len() == 3 && code.starts_with('2'),
            "the server answered {code}"
        );
        Ok(())
    }
}

fn quote(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn path(store: &Store) -> PathBuf {
    store.root().join("config.json")
}

/// Reads the settings, refusing a file that others could read or change.
fn load(store: &Store) -> Result<Config> {
    let path = path(store);
    let meta = match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
        result => result?,
    };
    ensure!(
        meta.is_file()
            && meta.uid() == rustix::process::getuid().as_raw()
            && meta.mode() & 0o077 == 0,
        "{} must be your own file with mode 600",
        path.display()
    );
    let config: Config = serde_json::from_slice(&fs::read(&path)?)
        .map_err(|_| anyhow::anyhow!("{} is not valid", path.display()))?;
    if let Some(ntfy) = &config.ntfy {
        ntfy.check().with_context(|| path.display().to_string())?;
    }
    Ok(config)
}

fn save(store: &Store, ntfy: Option<Ntfy>) -> Result<()> {
    let text = serde_json::to_vec_pretty(&Config { ntfy })?;
    store::write_atomic(&path(store), &text, 0o600)
}

fn random_topic() -> Result<String> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("sublet-{hex}"))
}

/// Turns on ntfy. A token is read from standard input.
pub fn ntfy(
    store: &Store,
    server: Option<String>,
    topic: Option<String>,
    token: bool,
    names: Option<bool>,
) -> Result<()> {
    let server = server.map(|server| server.trim_end_matches('/').to_string());
    // Settings for the same server stay unless they are given again.
    let old = load(store)?
        .ntfy
        .filter(|old| server.as_ref().is_none_or(|server| *server == old.server));
    let token = if token {
        let mut text = String::new();
        io::stdin().take(1024).read_to_string(&mut text)?;
        Some(text.trim().to_string())
    } else {
        old.as_ref().and_then(|old| old.token.clone())
    };
    let topic = topic.or(old.as_ref().map(|old| old.topic.clone()));
    let generated = topic.is_none();
    let ntfy = Ntfy {
        server: server
            .or(old.as_ref().map(|old| old.server.clone()))
            .unwrap_or_else(|| SERVER.into()),
        topic: match topic {
            Some(topic) => topic,
            None => random_topic()?,
        },
        token,
        names: names.unwrap_or_else(|| old.is_some_and(|old| old.names)),
    };
    ntfy.check()?;
    save(store, Some(ntfy.clone()))?;
    if generated {
        say!(
            "Subscribe to this topic, and keep it secret: {}",
            ntfy.topic
        );
    }
    say!(
        "Sublet notifies {} after cleanup. Try `sublet notify test`.",
        ntfy.server
    );
    Ok(())
}

pub fn off(store: &Store) -> Result<()> {
    save(store, None)?;
    say!("Notifications are off.");
    Ok(())
}

pub fn status(store: &Store) -> Result<()> {
    match load(store)?.ntfy {
        None => say!("Notifications are off."),
        Some(ntfy) => say!(
            "Sublet notifies {} after cleanup, {} names and {} a token.",
            ntfy.server,
            if ntfy.names { "with" } else { "without" },
            if ntfy.token.is_some() {
                "with"
            } else {
                "without"
            },
        ),
    }
    Ok(())
}

pub fn test(store: &Store) -> Result<()> {
    let ntfy = load(store)?
        .ntfy
        .context("notifications are off; run `sublet notify ntfy`")?;
    ntfy.send("This is a test. Nothing was deleted.")
        .context("send the test message")?;
    say!("Sent. Check that it arrived.");
    Ok(())
}

fn message(deleted: &[Deleted], names: bool) -> String {
    let total = deleted.iter().map(|d| d.bytes).sum();
    let count = match deleted.len() {
        1 => "1 folder".to_string(),
        n => format!("{n} folders"),
    };
    let mut message = format!("Deleted {count}, {}.", text::bytes(total));
    if names {
        for d in deleted.iter().take(MAX_NAMES) {
            let what = text::clean(&d.lease.label(), true);
            message.push_str(&format!(
                "\n{what}, {}, {}",
                text::bytes(d.bytes),
                d.reason.label()
            ));
        }
        if deleted.len() > MAX_NAMES {
            message.push_str(&format!("\nand {} more", deleted.len() - MAX_NAMES));
        }
    }
    message
}

/// Tells the person that macOS keeps a storage space from the app an agent
/// runs in. Without names, the space and its path are left out.
pub fn blocked(store: &Store, app: &str, message: &str) {
    let sent = load(store).and_then(|config| match config.ntfy {
        Some(ntfy) => {
            let detail = match ntfy.names {
                true => message.to_string(),
                false => "Run `sublet space list` to see which.".into(),
            };
            ntfy.send(&format!(
                "macOS keeps a storage space from agents in {app}, so they use the next one. {detail}"
            ))
        }
        None => Ok(()),
    });
    if let Err(e) = sent {
        let e = text::clean(&format!("{e:#}"), text::unicode());
        warn!("sublet: the notification was not sent: {e}");
    }
}

fn fallback_message(reasons: &str, names: bool) -> String {
    match names {
        true => format!("Agents are using the internal disk, because {reasons}."),
        // The reasons can name a space and its path.
        false => "Agents are using the internal disk, because a storage space cannot be used. \
            Run `sublet space list` to see why."
            .into(),
    }
}

/// Tells the person that agents use the internal disk while spaces exist.
/// Without names, the reasons are left out.
pub fn fallback(store: &Store, reasons: &str) {
    let sent = load(store).and_then(|config| match config.ntfy {
        Some(ntfy) => ntfy.send(&fallback_message(reasons, ntfy.names)),
        None => Ok(()),
    });
    if let Err(e) = sent {
        let e = text::clean(&format!("{e:#}"), text::unicode());
        warn!("sublet: the notification was not sent: {e}");
    }
}

/// Sends one message about a finished cleanup. A failure never matters to it.
pub fn deleted(store: &Store, deleted: &[Deleted]) {
    if deleted.is_empty() {
        return;
    }
    let sent = load(store).and_then(|config| match config.ntfy {
        Some(ntfy) => ntfy.send(&message(deleted, ntfy.names)),
        None => Ok(()),
    });
    if let Err(e) = sent {
        let e = text::clean(&format!("{e:#}"), text::unicode());
        warn!("sublet: the notification was not sent: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Reason;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        os::unix::fs::PermissionsExt,
        sync::mpsc,
        thread,
    };

    fn serve(status: &'static str) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut request, mut length) = (String::new(), 0);
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap();
                    }
                    if line.trim().is_empty() {
                        break;
                    }
                    request.push_str(&line);
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                request.push_str(&String::from_utf8(body).unwrap());
                let mut stream = stream;
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: 0\r\nLocation: /x\r\n\r\n"
                )
                .unwrap();
                send.send(request).unwrap();
            }
        });
        (server, receive)
    }

    fn ntfy(server: &str) -> Ntfy {
        Ntfy {
            server: server.into(),
            topic: "secret-topic".into(),
            token: Some("tk_secret\"\\".into()),
            names: false,
        }
    }

    #[test]
    fn sends_the_message_and_token() {
        let (server, requests) = serve("200 OK");
        ntfy(&server).send("a \"quote\" \\ and\n@new line").unwrap();
        let request = requests.recv().unwrap();
        assert!(request.starts_with("POST / "), "{request}");
        assert!(request.contains("Authorization: Bearer tk_secret\"\\\r\n"));
        let body: serde_json::Value =
            serde_json::from_str(request.lines().last().unwrap()).unwrap();
        assert_eq!(body["topic"], "secret-topic");
        assert_eq!(body["message"], "a \"quote\" \\ and\n@new line");
    }

    #[test]
    fn local_messages_skip_proxies() {
        let (server, requests) = serve("200 OK");
        let (proxy, proxied) = serve("200 OK");
        let ntfy = ntfy(&server);
        let mut curl = Command::new("/usr/bin/curl");
        curl.env("http_proxy", &proxy).env("ALL_PROXY", &proxy);
        ntfy.post(&mut curl, &ntfy.request("x")).unwrap();
        assert!(requests.recv().unwrap().contains("secret-topic"));
        assert!(proxied.try_recv().is_err());
    }

    #[test]
    fn settings_stay_until_the_server_changes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(&dir.path().join("home")).unwrap();
        save(&store, Some(ntfy("https://a.example"))).unwrap();
        super::ntfy(&store, None, None, false, Some(true)).unwrap();
        let kept = load(&store).unwrap().ntfy.unwrap();
        assert!(kept.names && kept.token.is_some());
        super::ntfy(&store, None, None, false, Some(false)).unwrap();
        assert!(!load(&store).unwrap().ntfy.unwrap().names);
        assert_eq!(
            (&kept.server[..], &kept.topic[..]),
            ("https://a.example", "secret-topic")
        );
        super::ntfy(&store, Some("https://b.example/".into()), None, false, None).unwrap();
        let new = load(&store).unwrap().ntfy.unwrap();
        assert!(!new.names && new.token.is_none() && new.topic != kept.topic);
    }

    #[test]
    fn other_answers_are_failures() {
        for status in ["302 Found", "403 Forbidden", "429 Too Many", "500 Error"] {
            let (server, _requests) = serve(status);
            let error = format!("{:#}", ntfy(&server).send("x").unwrap_err());
            assert!(
                error.contains(&status[..3]) && !error.contains("secret"),
                "{error}"
            );
        }
        let closed = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        assert!(ntfy(&format!("http://{closed}")).send("x").is_err());
    }

    #[test]
    fn checks_settings() {
        for (server, good) in [
            ("https://ntfy.sh", true),
            ("https://ntfy.example.com:8443", true),
            ("http://localhost:80", true),
            ("http://[::1]:8080", true),
            ("http://ntfy.example.com", false),
            ("http://localhost.evil.com", false),
            ("http://127.0.0.1:80@evil.com", false),
            ("https://user@host", false),
            ("https://host/path", false),
            ("https://a\"\nurl = x", false),
            ("file:///etc/passwd", false),
            ("ntfy.sh", false),
        ] {
            assert_eq!(ntfy(server).check().is_ok(), good, "{server}");
        }
        for topic in ["", "a/b", "a b", "a\nb"] {
            let mut bad = ntfy(SERVER);
            bad.topic = topic.into();
            assert!(bad.check().is_err());
        }
        let mut bad = ntfy(SERVER);
        bad.token = Some("a\nheader = x".into());
        assert!(bad.check().is_err());
    }

    #[test]
    fn settings_are_private() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(&dir.path().join("home")).unwrap();
        assert!(load(&store).unwrap().ntfy.is_none());
        save(&store, Some(ntfy(SERVER))).unwrap();
        let file = path(&store);
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        assert_eq!(load(&store).unwrap().ntfy, Some(ntfy(SERVER)));
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load(&store).is_err());
        fs::remove_file(&file).unwrap();
        let real = dir.path().join("real");
        fs::write(&real, "{}").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&real, &file).unwrap();
        assert!(load(&store).is_err());
        assert!(random_topic().unwrap().len() == 39);
    }

    #[test]
    fn names_are_sent_only_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(&dir.path().join("home")).unwrap();
        let project = dir.path().join("my\u{202e}app");
        fs::create_dir(&project).unwrap();
        let lease = store.lease(&project, Some("build"), None, None).unwrap().0;
        let one = Deleted {
            path: "/secret/path".into(),
            lease,
            bytes: 1_000,
            freed: 1_000,
            reason: Reason::Idle,
            folder: None,
        };
        let many = vec![one.clone(); 7];
        assert_eq!(message(&many[..1], false), "Deleted 1 folder, 1.0 KB.");
        assert_eq!(message(&many, false), "Deleted 7 folders, 7.0 KB.");
        let text = message(&many, true);
        assert!(text.contains("my?app / build, 1.0 KB, idle") && text.ends_with("and 2 more"));
        assert!(!text.contains("/secret") && !text.contains(dir.path().to_str().unwrap()));
    }

    #[test]
    fn fallback_names_reasons_only_when_asked() {
        let reasons = "dev-boy at /Volumes/Dev Boy/sublet did not respond";
        assert_eq!(
            fallback_message(reasons, true),
            "Agents are using the internal disk, because dev-boy at /Volumes/Dev Boy/sublet did not respond."
        );
        let text = fallback_message(reasons, false);
        assert_eq!(
            text,
            "Agents are using the internal disk, because a storage space cannot be used. \
            Run `sublet space list` to see why."
        );
        assert!(!text.contains("dev-boy") && !text.contains("/Volumes"));
    }
}
