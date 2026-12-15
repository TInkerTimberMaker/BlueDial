//! Signing the player in to Plex, and out again, from the touch screen.
//!
//! Plexamp is signed in when it holds a saved token. Without one it asks, as it
//! starts, for a claim code from plex.tv/claim: twenty-odd letters, far too many
//! to type on a touch screen. So the screen shows a four-letter code instead, of
//! the kind a television shows. The listener enters it at plex.tv/link on a
//! phone; Plex then lets this app ask for a claim code on their behalf, and that
//! is handed to Plexamp through its environment as it starts. Neither the code
//! nor the short-lived token that fetches it is written down or logged here.
//!
//! Signing out stops Plexamp and removes what it saved about the account (the
//! token, the servers it found and the queue), leaving its other settings alone.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use crate::plexamp::Config;

/// How long Plexamp is given to trade the code for a sign-in.
const CLAIM_WAIT: Duration = Duration::from_secs(60);
/// After the token appears, Plexamp is left this long to finish saving the rest.
const SETTLE: Duration = Duration::from_secs(6);
/// How a claim code begins.
const CODE_START: &str = "claim-";
/// How often plex.tv is asked whether the code on the screen has been entered.
const LINK_ASKED_EVERY: Duration = Duration::from_secs(2);
/// The name Plex shows the listener for what is asking to sign in.
const PRODUCT: &str = "Blue Dial";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    /// False where Plexamp is not a service on this machine (a development machine).
    pub available: bool,
    pub signed_in: bool,
    pub user: String,
    pub player: String,
    pub busy: bool,
    /// The code to enter at plex.tv/link, while one is waiting to be entered.
    pub link_code: String,
    /// What is happening, or what went wrong, in a sentence.
    pub note: String,
    /// A sign-in has just worked: everything that talks to Plex should start afresh.
    pub restart: bool,
}

pub enum Request {
    /// Say how things stand; when signed out with no code showing, fetch one.
    Refresh,
    SignOut,
    /// What the player is to be called when it signs in.
    Name(String),
    /// The page has been left: stop waiting on the code.
    Leave,
}

/// A code waiting to be entered at plex.tv/link.
struct Link {
    id: u64,
    code: String,
    until: Instant,
}

/// The code and how long it lasts, from what plex.tv answers when asked for one.
pub fn parse_link(answer: &serde_json::Value) -> Option<(u64, String, u64)> {
    let code = answer["code"].as_str().filter(|code| (4..=8).contains(&code.len()) && code.bytes().all(|byte| byte.is_ascii_alphanumeric()))?;
    Some((answer["id"].as_u64()?, code.to_uppercase(), answer["expiresIn"].as_u64().unwrap_or(600)))
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(10))).build().into()
}

fn new_link(client: &str, name: &str) -> Result<Link, String> {
    let body = agent()
        .post("https://plex.tv/api/v2/pins")
        .header("Accept", "application/json")
        .header("X-Plex-Product", PRODUCT)
        .header("X-Plex-Device-Name", name)
        .header("X-Plex-Client-Identifier", client)
        .send_empty()
        .and_then(|mut answer| answer.body_mut().read_to_string())
        .map_err(|error| error.to_string())?;
    let (id, code, lasts) = serde_json::from_str(&body).ok().as_ref().and_then(parse_link).ok_or("plex.tv gave no code")?;
    Ok(Link { id, code, until: Instant::now() + Duration::from_secs(lasts.saturating_sub(10)) })
}

/// The token Plex issues once the code has been entered, if it has been.
fn link_token(client: &str, link: &Link) -> Option<String> {
    let body = agent()
        .get(&format!("https://plex.tv/api/v2/pins/{}", link.id))
        .header("Accept", "application/json")
        .header("X-Plex-Client-Identifier", client)
        .call()
        .and_then(|mut answer| answer.body_mut().read_to_string())
        .ok()?;
    let answer: serde_json::Value = serde_json::from_str(&body).ok()?;
    answer["authToken"].as_str().filter(|token| !token.is_empty()).map(str::to_string)
}

/// A claim code for the account that entered the link code.
fn fetch_claim(client: &str, token: &str) -> Result<String, String> {
    let body = agent()
        .get("https://plex.tv/api/claim/token.json")
        .header("Accept", "application/json")
        .header("X-Plex-Product", PRODUCT)
        .header("X-Plex-Client-Identifier", client)
        .header("X-Plex-Token", token)
        .call()
        .and_then(|mut answer| answer.body_mut().read_to_string())
        .map_err(|error| error.to_string())?;
    let answer: serde_json::Value = serde_json::from_str(&body).map_err(|error| error.to_string())?;
    answer["token"].as_str().and_then(claim_code).ok_or_else(|| "plex.tv gave no claim code".to_string())
}

/// This app's own name to plex.tv: made once, then kept, so it shows as one device.
fn client_id() -> String {
    let file = crate::local_setting_file("client-id");
    let saved = std::fs::read_to_string(&file).unwrap_or_default().trim().to_string();
    if saved.len() >= 16 && saved.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-') {
        return saved;
    }
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|since| since.as_nanos()).unwrap_or(0);
    let made = format!("faceplate-{:x}-{:x}", nanos, std::process::id());
    let _ = crate::write_whole(&file, &made);
    made
}

/// What the player is called until it is given a name of its own.
pub const FIRST_NAME: &str = "Blue Dial";

fn machine_name() -> String {
    FIRST_NAME.to_string()
}

/// One of Plexamp's saved values without the letter it puts in front to say what
/// kind it is ("S" for words, "N" for a number, "B" for yes or no).
pub fn value(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let mut letters = raw.chars();
    let kind = letters.next()?;
    let rest = if matches!(kind, 'S' | 'N' | 'B') { letters.as_str() } else { raw };
    let rest = rest.trim().trim_matches('"');
    (!rest.is_empty() && rest != "null").then(|| rest.to_string())
}

/// A claim code as plex.tv gives it, or nothing if what was typed cannot be one.
pub fn claim_code(typed: &str) -> Option<String> {
    let typed = typed.trim();
    let rest = typed.strip_prefix(CODE_START)?;
    ((8..=64).contains(&rest.len()) && rest.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')).then(|| typed.to_string())
}

/// A name for the player: a few words, nothing odd in it.
pub fn player_name(typed: &str) -> Option<String> {
    let typed = typed.trim();
    (!typed.is_empty() && typed.chars().count() <= 32 && typed.chars().all(|letter| letter.is_alphanumeric() || " -_'.".contains(letter))).then(|| typed.to_string())
}

/// Whether one of Plexamp's settings files is about the account, by its name on disk.
pub fn about_account(file: &str) -> bool {
    ["user%3A", "server%3A", "cloud%3A", "discovery%3A", "resources"].iter().any(|part| file.strip_prefix("%40Plexamp%3A").is_some_and(|rest| rest.starts_with(part)))
}

/// How the Plexamp service is started: (the command and what follows it, the folder it runs in).
pub fn parse_unit(shown: &str) -> Option<(Vec<String>, String)> {
    let line = |key: &str| shown.lines().find_map(|line| line.strip_prefix(key));
    let command: Vec<String> = line("ExecStart=")?.split_once("argv[]=")?.1.split(" ;").next()?.split_whitespace().map(str::to_string).collect();
    let folder = line("WorkingDirectory=")?.trim().to_string();
    (!command.is_empty() && folder.starts_with('/')).then_some((command, folder))
}

fn unit() -> Option<(Vec<String>, String)> {
    let shown = Command::new("systemctl").args(["show", "plexamp", "-p", "ExecStart", "-p", "WorkingDirectory"]).stdin(Stdio::null()).output().ok()?;
    parse_unit(&String::from_utf8_lossy(&shown.stdout))
}

fn service(action: &str) -> Result<(), String> {
    let done = Command::new("sudo").args(["-n", "systemctl", action, "plexamp"]).stdin(Stdio::null()).output().map_err(|error| error.to_string())?;
    if done.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&done.stderr).lines().last().unwrap_or("the player's service did not answer").trim().to_string())
    }
}

fn signed_in(config: &Config) -> bool {
    config.saved_value("@Plexamp:user:token").is_some()
}

/// Ask a program to finish, and make it if it will not.
fn end(child: &mut Child) {
    let _ = Command::new("kill").args(["-TERM", &child.id().to_string()]).status();
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn sign_out(folder: &Path) -> Result<(), String> {
    service("stop").map_err(|error| format!("Couldn\u{2019}t stop the player: {error}"))?;
    let listed = std::fs::read_dir(folder).map_err(|error| format!("Couldn\u{2019}t read the player\u{2019}s settings: {error}"))?;
    for entry in listed.flatten() {
        if entry.file_name().to_str().is_some_and(about_account) {
            std::fs::remove_file(entry.path()).map_err(|error| format!("Couldn\u{2019}t remove the sign-in: {error}"))?;
        }
    }
    // The queue points at songs on the account's server.
    if let Some(above) = folder.parent() {
        let _ = std::fs::remove_file(above.join("PlayQueue.json"));
    }
    Ok(())
}

fn sign_in(config: &Config, code: &str, name: &str) -> Result<(), String> {
    let (command, folder) = unit().ok_or("Couldn\u{2019}t find how the player is started")?;
    // The service has nothing to do while signed out; it must not be running beside this.
    let _ = service("stop");
    let mut plexamp = Command::new(&command[0])
        .args(&command[1..])
        .current_dir(folder)
        .env("PLEXAMP_CLAIM_TOKEN", code)
        .env("PLEXAMP_PLAYER_NAME", name)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("Couldn\u{2019}t start the player: {error}"))?;
    let began = Instant::now();
    loop {
        if signed_in(config) {
            break;
        }
        // Plexamp gives up on a code that plex.tv refuses.
        if matches!(plexamp.try_wait(), Ok(Some(_))) {
            return Err("The player wouldn\u{2019}t sign in. Tap New code to try again.".into());
        }
        if began.elapsed() > CLAIM_WAIT {
            end(&mut plexamp);
            return Err("Plex didn\u{2019}t answer the player. Check the network, then tap New code.".into());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    std::thread::sleep(SETTLE);
    end(&mut plexamp);
    service("start").map_err(|error| format!("Signed in, but the player didn\u{2019}t start: {error}"))
}

/// Carries out what the account page asks, one thing at a time, and reports back after each.
pub fn worker(config: Config, requests: Receiver<Request>, publish: impl Fn(State)) {
    if let Ok(demo) = std::env::var("FACEPLATE_ACCOUNT_DEMO") {
        let signed_in = demo == "in";
        publish(State { available: true, signed_in, user: "listener".into(), player: "Workshop".into(), link_code: if signed_in { String::new() } else { "K7QX".into() }, ..State::default() });
        for _ in requests {}
        return;
    }
    let folder: Option<PathBuf> = config.settings_folder().map(Path::to_path_buf);
    let available = cfg!(target_os = "linux") && folder.is_some() && unit().is_some();
    let saved_name = || config.saved_value("@Plexamp:settings:playerName").or_else(|| config.saved_value("@Plexamp:player:name")).unwrap_or_default();
    let report = |note: &str, busy: bool, restart: bool, link: &Option<Link>| {
        publish(State {
            available,
            signed_in: signed_in(&config),
            user: config.saved_value("@Plexamp:user:name").unwrap_or_default(),
            player: saved_name(),
            busy,
            link_code: link.as_ref().map(|link| link.code.clone()).unwrap_or_default(),
            note: note.to_string(),
            restart,
        })
    };
    let client = client_id();
    let mut name = player_name(&saved_name()).unwrap_or_else(machine_name);
    let mut link: Option<Link> = None;
    // A player that starts signed out shows its code at once.
    let begin = |name: &str, link: &mut Option<Link>| match new_link(&client, name) {
        Ok(new) => {
            *link = Some(new);
            report("", false, false, link);
        }
        Err(error) => {
            eprintln!("account: no link code: {error}");
            *link = None;
            report("Couldn\u{2019}t reach plex.tv. Check the network, then tap New code.", false, false, link);
        }
    };
    if available && !signed_in(&config) {
        begin(&name, &mut link);
    } else {
        report("", false, false, &link);
    }
    loop {
        // While a code is showing, plex.tv is asked now and then whether it has been entered.
        let request = if link.is_some() {
            match requests.recv_timeout(LINK_ASKED_EVERY) {
                Ok(request) => Some(request),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match requests.recv() {
                Ok(request) => Some(request),
                Err(_) => return,
            }
        };
        let (Some(folder), true) = (&folder, available) else {
            report("Signing in and out only works on the player itself", false, false, &link);
            continue;
        };
        match request {
            Some(Request::Name(typed)) => name = player_name(&typed).unwrap_or_else(machine_name),
            Some(Request::Leave) => link = None,
            Some(Request::Refresh) => {
                if signed_in(&config) {
                    link = None;
                    report("", false, false, &link);
                } else if link.is_none() {
                    begin(&name, &mut link);
                } else {
                    report("", false, false, &link);
                }
            }
            Some(Request::SignOut) => {
                report("Signing out\u{2026}", true, false, &link);
                match sign_out(folder) {
                    Ok(()) => {
                        // Every part of the app that was using the account's server lets go of it now.
                        crate::plexamp::forget_servers();
                        begin(&name, &mut link)
                    }
                    Err(error) => {
                        eprintln!("account: {error}");
                        report(&error, false, false, &link);
                    }
                }
            }
            None => {
                let Some(waiting) = &link else { continue };
                if Instant::now() > waiting.until {
                    link = None;
                    report("That code ran out. Tap New code for another.", false, false, &link);
                    continue;
                }
                let Some(token) = link_token(&client, waiting) else { continue };
                link = None;
                report("Signing in\u{2026} this takes a few seconds", true, false, &link);
                // The token is used for this one thing and then dropped.
                let outcome = fetch_claim(&client, &token).map_err(|error| {
                    eprintln!("account: no claim code: {error}");
                    "Plex accepted the code but wouldn\u{2019}t let the player sign in. Tap New code to try again.".to_string()
                });
                drop(token);
                match outcome.and_then(|code| sign_in(&config, &code, &name)) {
                    Ok(()) => report("Signed in. Starting the player\u{2026}", true, true, &link),
                    Err(error) => {
                        eprintln!("account: sign-in did not work");
                        report(&error, false, false, &link);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_values_lose_their_kind_letter() {
        assert_eq!(value("SHifi").as_deref(), Some("Hifi"));
        assert_eq!(value("N166946329\n").as_deref(), Some("166946329"));
        assert_eq!(value("Btrue").as_deref(), Some("true"));
        assert_eq!(value("\"quoted\"").as_deref(), Some("quoted"));
        assert_eq!((value(""), value("S"), value("null"), value("Snull")), (None, None, None, None));
    }

    #[test]
    fn reads_the_code_plex_gives_for_linking() {
        let answer = serde_json::json!({ "id": 1234567890u64, "code": "k7qx", "expiresIn": 900, "authToken": null });
        assert_eq!(parse_link(&answer), Some((1234567890, "K7QX".to_string(), 900)));
        assert_eq!(parse_link(&serde_json::json!({ "id": 1, "code": "<b>" })), None);
        assert_eq!(parse_link(&serde_json::json!({ "code": "ABCD" })), None);
        assert_eq!(parse_link(&serde_json::json!({ "errors": [] })), None);
    }

    /// Talks to plex.tv, so it only runs when asked for by name.
    #[test]
    #[ignore]
    fn plex_gives_a_link_code_and_says_it_is_not_yet_entered() {
        let link = new_link("faceplate-test-0001", "Test").unwrap();
        assert_eq!(link.code.len(), 4);
        assert_eq!(link_token("faceplate-test-0001", &link), None);
        assert!(fetch_claim("faceplate-test-0001", "not-a-token").is_err());
    }

    #[test]
    fn only_a_claim_code_is_taken_as_one() {
        assert_eq!(claim_code(" claim-aBc123_xyz-9876543210 ").as_deref(), Some("claim-aBc123_xyz-9876543210"));
        assert_eq!(claim_code("claim-"), None);
        assert_eq!(claim_code("claim-short"), None);
        assert_eq!(claim_code("aBc123xyz9876543210"), None);
        assert_eq!(claim_code("claim-abc123; rm -rf ~"), None);
        assert_eq!(claim_code("claim-abc 123 xyz 987"), None);
    }

    #[test]
    fn a_player_name_is_a_few_plain_words() {
        assert_eq!(player_name("  Dad's Workshop ").as_deref(), Some("Dad's Workshop"));
        assert_eq!(player_name(""), None);
        assert_eq!(player_name("a\nb"), None);
        assert_eq!(player_name(&"x".repeat(33)), None);
    }

    #[test]
    fn signing_out_removes_the_account_and_keeps_the_settings() {
        for gone in ["%40Plexamp%3Auser%3Atoken", "%40Plexamp%3Auser%3Aname", "%40Plexamp%3Aresources", "%40Plexamp%3Aserver%3Aidentifier", "%40Plexamp%3Acloud%3Ausers", "%40Plexamp%3Adiscovery%3Ahubs"] {
            assert!(about_account(gone), "{gone}");
        }
        for kept in ["%40Plexamp%3Asettings%3Aequalizer", "%40Plexamp%3Asettings%3AplayerName", "%40Plexamp%3Aplayer%3Aidentifier", "%40Plexamp%3Ahttp%3Aport", "%40Plexamp%3Astate", "user%3Atoken", "notes.txt"] {
            assert!(!about_account(kept), "{kept}");
        }
    }

    #[test]
    fn reads_how_the_player_is_started() {
        let shown = "WorkingDirectory=/home/pi/plexamp\nExecStart={ path=/usr/bin/node ; argv[]=/usr/bin/node /home/pi/plexamp/js/index.js ; ignore_errors=no ; start_time=[n/a] ; stop_time=[n/a] ; pid=0 ; code=(null) ; status=0/0 }\n";
        assert_eq!(parse_unit(shown), Some((vec!["/usr/bin/node".to_string(), "/home/pi/plexamp/js/index.js".to_string()], "/home/pi/plexamp".to_string())));
        assert_eq!(parse_unit("ExecStart=\nWorkingDirectory=\n"), None);
        assert_eq!(parse_unit(""), None);
    }
}
