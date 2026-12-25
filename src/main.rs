//! Translates an app repo's lang files through the service, for the `translate-lang` action
//! (this repo's `action.yml`), or by hand with musora-translate's `bin/sync`:
//! `translate-sync sync --url <service> --app <app> --source lang/en --target 'lang/{locale}' --locale es=es-419
//!   --format laravel-php|json [--instrument all] [--timeout 900]` sends every English text under `--source` to
//!   `POST /v1/strings` (keys are the file's path without extension, then the dotted path in it; one over 255
//!   characters goes as a fingerprint, `service_key`), waits on
//!   `GET /v1/strings` while any is pending, and writes each locale's files under `--target`: the same files and order,
//!   each text that has a served translation, and nothing for the rest, so the app falls back to English for them.
//!   Target files without a source are deleted.
//! `translate-sync commit-token --url <service>` prints the token `POST /v1/github-token` gives the calling repo's
//!   workflow for its commit.
//! Both keep trying for five minutes while the service is away (`retry`). The token they send is TRANSLATE_TOKEN (a
//!   `tr_` one, by hand), or without it the GitHub job's own OIDC token (`Token::Github`).
//! `translate-sync check --source … --target … --locale … --format …` is the parity check, without the service: every
//!   target file has a source file and no key the source lacks.
//! `--source` may also be one file (`locales/en.json`, with `--target 'locales/{locale}.json'`), for apps that keep a
//!   single file per locale: then keys are the dotted path alone.
//! A Laravel file is read through `php` (it is code); JSON is read as it is.

mod tree;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, ExitCode};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tree::Node;

const USAGE: &str = "usage: translate-sync sync --url <service> --app <app> --source <dir or file>
         --target <dir or file with {locale}>
         --locale <dir locale>=<service lang>… --format laravel-php|json [--instrument <i>] [--timeout <seconds>]
       translate-sync commit-token --url <service>
       translate-sync check --source <dir or file> --target <dir or file with {locale}> --locale <dir locale>=<service lang>…
         --format laravel-php|json";
/// The most strings `POST /v1/strings` takes at once.
const BATCH: usize = 1000;
/// The longest English the service takes.
const MAX_EN: usize = 5000;
/// The longest key the service takes, in UTF-16 units as it counts them.
const MAX_KEY: usize = 255;
const POLL: Duration = Duration::from_secs(10);
/// How often a request is repeated while the service is away, and for how long.
const RETRY: Duration = Duration::from_secs(30);
const AWAY: Duration = Duration::from_secs(300);
/// How long one GitHub OIDC token is used. They live for minutes, less than a wait for translations can take.
const FRESH: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Format {
    LaravelPhp,
    Json,
}

impl Format {
    fn ext(self) -> &'static str {
        match self {
            Format::LaravelPhp => "php",
            Format::Json => "json",
        }
    }
}

#[derive(Debug, PartialEq)]
struct Args {
    sync: bool,
    url: String,
    app: String,
    source: PathBuf,
    target: String,
    /// (the locale in target paths, the service's lang)
    locales: Vec<(String, String)>,
    format: Format,
    instrument: String,
    timeout: u64,
}

fn parse(args: &[String]) -> Option<Args> {
    let (cmd, flags) = args.split_first()?;
    let sync = match cmd.as_str() {
        "sync" => true,
        "check" => false,
        _ => return None,
    };
    let mut a = Args {
        sync,
        url: String::new(),
        app: String::new(),
        source: PathBuf::new(),
        target: String::new(),
        locales: vec![],
        format: Format::LaravelPhp,
        instrument: "all".into(),
        timeout: 900,
    };
    let mut format = None;
    for pair in flags.chunks(2) {
        let [flag, v] = pair else { return None };
        match (flag.as_str(), sync) {
            ("--url", true) => a.url = v.trim_end_matches('/').into(),
            ("--app", true) => a.app = v.clone(),
            ("--instrument", true) => a.instrument = v.clone(),
            ("--timeout", true) => a.timeout = v.parse().ok()?,
            ("--source", _) => a.source = v.into(),
            ("--target", _) => a.target = v.clone(),
            ("--locale", _) => {
                let (dir, lang) = v.split_once('=')?;
                a.locales.push((dir.into(), lang.into()));
            }
            ("--format", _) => {
                format = Some(match v.as_str() {
                    "laravel-php" => Format::LaravelPhp,
                    "json" => Format::Json,
                    _ => return None,
                })
            }
            _ => return None,
        }
    }
    a.format = format?;
    let ext = format!(".{}", a.format.ext());
    let missing = a.source.as_os_str().is_empty()
        || (single(&a) && !a.target.ends_with(&ext))
        || !a.target.contains("{locale}")
        || a.locales.is_empty()
        || (sync && (a.url.is_empty() || a.app.is_empty()));
    (!missing).then_some(a)
}

/// Whether `--source` is one file rather than a directory.
fn single(a: &Args) -> bool {
    a.source.extension().is_some_and(|e| e == a.format.ext())
}

/// The source's lang files as paths relative to it: for a single file, one empty path.
fn source_files(a: &Args) -> Result<Vec<PathBuf>, String> {
    if single(a) {
        return Ok(vec![PathBuf::new()]);
    }
    files(&a.source, a.format.ext())
}

/// `rel` under `base`; the empty path is `base` itself (a single file).
fn at(base: &Path, rel: &Path) -> PathBuf {
    if rel.as_os_str().is_empty() {
        base.into()
    } else {
        base.join(rel)
    }
}

/// The target's lang files for a locale, as paths relative to its directory (one empty path for an existing single
/// file).
fn target_files(a: &Args, dir: &Path) -> Result<Vec<PathBuf>, String> {
    if single(a) {
        return Ok(if dir.is_file() {
            vec![PathBuf::new()]
        } else {
            vec![]
        });
    }
    files(dir, a.format.ext())
}

/// Every lang file under `dir` with `ext`, as paths relative to it, sorted.
fn files(dir: &Path, ext: &str) -> Result<Vec<PathBuf>, String> {
    fn walk(root: &Path, dir: &Path, ext: &str, out: &mut Vec<PathBuf>) -> Result<(), String> {
        let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        for entry in entries {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path.is_dir() {
                walk(root, &path, ext, out)?;
            } else if path.extension().is_some_and(|e| e == ext) {
                out.push(path.strip_prefix(root).expect("under root").to_path_buf());
            }
        }
        Ok(())
    }
    let mut out = vec![];
    if dir.is_dir() {
        walk(dir, dir, ext, &mut out)?;
    }
    out.sort();
    Ok(out)
}

/// A file's key part: its path without the extension, `/`-separated, dots escaped.
fn prefix(rel: &Path) -> String {
    rel.with_extension("")
        .components()
        .map(|c| {
            c.as_os_str()
                .to_string_lossy()
                .replace('\\', "\\\\")
                .replace('.', "\\.")
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn read(path: &Path, format: Format) -> Result<Node, String> {
    let json = match format {
        Format::Json => {
            std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?
        }
        Format::LaravelPhp => {
            let out = Process::new("php")
                .args([
                    "-r",
                    "echo json_encode(require $argv[1], JSON_THROW_ON_ERROR | JSON_UNESCAPED_UNICODE);",
                ])
                .arg(path)
                .output()
                .map_err(|e| format!("php: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "{}: php failed: {}",
                    path.display(),
                    String::from_utf8_lossy(&out.stderr)
                ));
            }
            String::from_utf8(out.stdout).map_err(|e| e.to_string())?
        }
    };
    serde_json::from_str(&json).map_err(|e| format!("{}: {e}", path.display()))
}

fn render(node: &Node, format: Format) -> String {
    match format {
        Format::LaravelPhp => tree::to_php(node),
        Format::Json => tree::to_json(node),
    }
}

/// A request that got no answer.
#[derive(Debug, PartialEq)]
enum Failed {
    /// No connection, or it broke or timed out: worth repeating.
    Away(String),
    Other(String),
}

type Reply = Result<(u16, Value), Failed>;

/// The service, behind a trait so the flow can be tested without it.
trait Service {
    fn post(&self, body: &Value) -> Reply;
    fn get(&self, query: &[(&str, &str)]) -> Reply;
    fn commit_token(&self) -> Reply;
    fn sleep(&self, d: Duration);
    /// Time since some fixed moment.
    fn now(&self) -> Duration;
    fn say(&self, line: &str);
}

/// Makes a request, again every `RETRY` for up to `AWAY` while the service is away: no connection, a timeout, 502, 503
/// or 504. Any other answer is returned as it is. Only for requests that are safe to repeat.
fn retry(
    svc: &impl Service,
    what: &str,
    request: impl Fn() -> Reply,
) -> Result<(u16, Value), String> {
    let start = svc.now();
    loop {
        let why = match request() {
            Ok((status @ 502..=504, res)) => format!("{status} {res}"),
            Ok(answer) => return Ok(answer),
            Err(Failed::Away(e)) => e,
            Err(Failed::Other(e)) => return Err(format!("{what}: {e}")),
        };
        if svc.now() - start + RETRY > AWAY {
            return Err(format!(
                "{what}: {why} (the service was away for {} minutes)",
                AWAY.as_secs() / 60
            ));
        }
        svc.say(&format!(
            "{what}: the service is away ({why}), trying again in {} seconds",
            RETRY.as_secs()
        ));
        svc.sleep(RETRY);
    }
}

enum Token {
    Given(String),
    /// The job's own OIDC token, asked from GitHub (the job needs `id-token: write`) and replaced once it's `FRESH` old.
    Github {
        request_url: String,
        request_token: String,
        fresh: Duration,
        current: RefCell<Option<(String, Instant)>>,
    },
}

impl Token {
    /// TRANSLATE_TOKEN, else what GitHub gives the job to ask for its token with.
    fn from_env(var: impl Fn(&str) -> Option<String>) -> Result<Token, String> {
        let var = |name| var(name).filter(|v| !v.is_empty());
        if let Some(token) = var("TRANSLATE_TOKEN") {
            return Ok(Token::Given(token));
        }
        match (
            var("ACTIONS_ID_TOKEN_REQUEST_URL"),
            var("ACTIONS_ID_TOKEN_REQUEST_TOKEN"),
        ) {
            (Some(request_url), Some(request_token)) => Ok(Token::Github {
                request_url,
                request_token,
                fresh: FRESH,
                current: RefCell::default(),
            }),
            _ => Err("no TRANSLATE_TOKEN, and no GitHub token: the calling job needs permissions: id-token: write".into()),
        }
    }
}

struct Http {
    client: reqwest::blocking::Client,
    url: String,
    token: Token,
    started: Instant,
}

/// A failed request: only one that could not be made at all isn't worth repeating.
fn failed(e: reqwest::Error) -> Failed {
    if e.is_builder() || e.is_redirect() {
        return Failed::Other(e.to_string());
    }
    if e.is_timeout() {
        return Failed::Away("timed out".into());
    }
    // reqwest's own text leaves out the reason ("Connection refused"), which is its innermost source.
    let mut cause: &dyn std::error::Error = &e;
    while let Some(source) = cause.source() {
        cause = source;
    }
    Failed::Away(format!("no answer: {cause}"))
}

impl Http {
    fn new(url: &str, token: Token) -> Http {
        Http {
            client: reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()
                .expect("an HTTP client"),
            url: url.into(),
            token,
            started: Instant::now(),
        }
    }

    fn bearer(&self) -> Result<String, Failed> {
        let (request_url, request_token, fresh, current) = match &self.token {
            Token::Given(token) => return Ok(token.clone()),
            Token::Github {
                request_url,
                request_token,
                fresh,
                current,
            } => (request_url, request_token, fresh, current),
        };
        if let Some((token, since)) = &*current.borrow() {
            if since.elapsed() < *fresh {
                return Ok(token.clone());
            }
        }
        let res = self
            .client
            .get(request_url)
            .query(&[("audience", &self.url)])
            .bearer_auth(request_token)
            .send()
            .map_err(failed)?;
        let status = res.status().as_u16();
        // Never the answer itself: it may hold a token.
        let refused = format!("GitHub gave no sign-in token: {status}");
        match status {
            200 => {}
            502..=504 => return Err(Failed::Away(refused)),
            _ => return Err(Failed::Other(refused)),
        }
        let body: Value = serde_json::from_str(&res.text().map_err(failed)?).unwrap_or_default();
        let token = body["value"]
            .as_str()
            .ok_or(Failed::Other(refused))?
            .to_string();
        // The runner hides it from the log from here on. On stderr: stdout may be captured (`commit-token`).
        eprintln!("::add-mask::{token}");
        *current.borrow_mut() = Some((token.clone(), Instant::now()));
        Ok(token)
    }

    fn send(&self, request: reqwest::blocking::RequestBuilder) -> Reply {
        let res = request.bearer_auth(self.bearer()?).send().map_err(failed)?;
        let status = res.status().as_u16();
        let text = res.text().map_err(failed)?;
        Ok((
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        ))
    }
}

impl Service for Http {
    fn post(&self, body: &Value) -> Reply {
        self.send(
            self.client
                .post(format!("{}/v1/strings", self.url))
                .json(body),
        )
    }
    fn get(&self, query: &[(&str, &str)]) -> Reply {
        self.send(
            self.client
                .get(format!("{}/v1/strings", self.url))
                .query(query),
        )
    }
    fn commit_token(&self) -> Reply {
        self.send(self.client.post(format!("{}/v1/github-token", self.url)))
    }
    fn sleep(&self, d: Duration) {
        std::thread::sleep(d)
    }
    fn now(&self) -> Duration {
        self.started.elapsed()
    }
    fn say(&self, line: &str) {
        eprintln!("{line}")
    }
}

/// The token the calling repo's workflow commits with.
fn commit_token(svc: &impl Service) -> Result<String, String> {
    let what = "POST /v1/github-token";
    match retry(svc, what, || svc.commit_token())? {
        (200..=299, res) => match res["token"].as_str() {
            Some(token) => Ok(token.into()),
            None => Err(format!("{what}: the answer has no token")),
        },
        (status, res) => Err(format!("{what}: {status} {res}")),
    }
}

/// What the service answered for a key.
#[derive(Clone, Debug, PartialEq)]
struct Answer {
    status: String,
    es: Option<String>,
    flags: Option<Value>,
}

/// The key sent to the service for `key`: itself when the service takes it, else its first 200 characters, `~` and the
/// first 16 hex of its sha256, which is the same every run and stays apart from other long keys.
fn service_key(key: &str) -> String {
    if key.encode_utf16().count() <= MAX_KEY {
        return key.into();
    }
    let mut units = 0;
    let start: String = key
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= 200
        })
        .collect();
    let hash = hex::encode(Sha256::digest(key.as_bytes()));
    format!("{start}~{}", &hash[..16])
}

/// Sends `strings` for `lang` and waits for them, giving up on pending ones after `timeout` seconds. Answers come back
/// under the original keys.
fn translate(
    svc: &impl Service,
    a: &Args,
    lang: &str,
    strings: &[(String, String, String)],
) -> Result<HashMap<String, Answer>, String> {
    let originals: HashMap<String, &str> = strings
        .iter()
        .map(|(k, _, _)| (service_key(k), k.as_str()))
        .collect();
    for part in strings.chunks(BATCH) {
        let body = json!({
            "app": a.app, "lang": lang, "instrument": a.instrument,
            "strings": part.iter().map(|(key, en, file)| json!({ "key": service_key(key), "en": en, "file": file })).collect::<Vec<_>>(),
        });
        match retry(svc, "POST /v1/strings", || svc.post(&body))? {
            (200 | 202, _) => {}
            (status, res) => return Err(format!("POST /v1/strings: {status} {res}")),
        }
    }
    // Counts the polls' own waits only, so time the service was away doesn't shorten the wait for translations.
    let mut waited = 0;
    loop {
        let (status, res) = retry(svc, "GET /v1/strings", || {
            svc.get(&[("app", &a.app), ("lang", lang)])
        })?;
        if status != 200 {
            return Err(format!("GET /v1/strings: {status} {res}"));
        }
        let got: HashMap<String, Answer> = res["strings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| {
                let key = s["key"].as_str()?;
                Some((
                    originals.get(key).copied().unwrap_or(key).to_string(),
                    Answer {
                        status: s["status"].as_str().unwrap_or_default().into(),
                        es: s["es"].as_str().map(String::from),
                        flags: s.get("flags").cloned(),
                    },
                ))
            })
            .collect();
        let pending = strings
            .iter()
            .filter(|(k, _, _)| got.get(k).is_none_or(|r| r.status == "pending"))
            .count();
        if pending == 0 || waited >= a.timeout {
            return Ok(got);
        }
        svc.say(&format!("{lang}: {pending} pending"));
        svc.sleep(POLL);
        waited += POLL.as_secs();
    }
}

fn target_dir(a: &Args, locale: &str) -> PathBuf {
    a.target.replace("{locale}", locale).into()
}

/// Runs `sync`; returns the summary to print.
fn sync(svc: &impl Service, a: &Args) -> Result<String, String> {
    let sources: Vec<(PathBuf, Node)> = source_files(a)?
        .into_iter()
        .map(|rel| read(&at(&a.source, &rel), a.format).map(|n| (rel, n)))
        .collect::<Result<_, _>>()?;
    let mut strings = vec![];
    let mut too_long = vec![];
    for (rel, node) in &sources {
        let file = at(&a.source, rel).display().to_string();
        for (key, en) in tree::flatten(&prefix(rel), node) {
            if en.chars().count() > MAX_EN {
                too_long.push(key);
            } else {
                strings.push((key, en, file.clone()));
            }
        }
    }
    let mut summary = String::new();
    for (locale, lang) in &a.locales {
        let dir = target_dir(a, locale);
        if dir == a.source {
            return Err(format!("--target for {locale} is the source"));
        }
        let got = if strings.is_empty() {
            HashMap::new()
        } else {
            translate(svc, a, lang, &strings)?
        };
        let served = |k: &str| got.get(k).and_then(|r| r.es.clone());
        for (rel, node) in &sources {
            let path = at(&dir, rel);
            let out = tree::rebuild(&prefix(rel), node, &served).unwrap_or(Node::Map(vec![]));
            std::fs::create_dir_all(path.parent().expect("a file has a parent"))
                .map_err(|e| format!("{}: {e}", path.display()))?;
            std::fs::write(&path, render(&out, a.format))
                .map_err(|e| format!("{}: {e}", path.display()))?;
        }
        for rel in target_files(a, &dir)? {
            if !sources.iter().any(|(r, _)| *r == rel) {
                std::fs::remove_file(dir.join(&rel)).map_err(|e| e.to_string())?;
            }
        }
        let count = |s: &str| {
            strings
                .iter()
                .filter(|(k, _, _)| got.get(k).is_some_and(|r| r.status == s))
                .count()
        };
        let translated = strings
            .iter()
            .filter(|(k, _, _)| served(k).is_some())
            .count();
        summary += &format!(
            "### {locale} ({lang})\n\n{translated} of {} texts translated; {} pending, {} flagged (served in English).\n",
            strings.len(),
            strings.len() - translated - count("flagged"),
            count("flagged"),
        );
        for (k, _, _) in strings
            .iter()
            .filter(|(k, _, _)| got.get(k).is_some_and(|r| r.status == "flagged"))
        {
            let flags = got[k].flags.clone().unwrap_or(Value::Null);
            summary += &format!("- flagged `{k}`: {flags}\n");
        }
    }
    for k in &too_long {
        summary += &format!("- skipped `{k}`: longer than {MAX_EN} characters\n");
    }
    Ok(summary)
}

/// The parity check: problems found, empty when none.
fn check(a: &Args) -> Result<Vec<String>, String> {
    let mut problems = vec![];
    for (locale, _) in &a.locales {
        let dir = target_dir(a, locale);
        for rel in target_files(a, &dir)? {
            let (src, path) = (at(&a.source, &rel), at(&dir, &rel));
            if !src.is_file() {
                problems.push(format!(
                    "{}: no source file {}",
                    path.display(),
                    src.display()
                ));
                continue;
            }
            let (target, source) = (read(&path, a.format)?, read(&src, a.format)?);
            for key in tree::extra_keys(&prefix(&rel), &target, &source) {
                problems.push(format!(
                    "{}: {key} is not in {}",
                    path.display(),
                    src.display()
                ));
            }
        }
    }
    Ok(problems)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let token = || Token::from_env(|name| std::env::var(name).ok());
    if let [cmd, flag, url] = args.as_slice() {
        if cmd == "commit-token" && flag == "--url" {
            return match token()
                .and_then(|token| commit_token(&Http::new(url.trim_end_matches('/'), token)))
            {
                Ok(token) => {
                    println!("{token}");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    // `::error::` puts it on the pull request's check too.
                    eprintln!("::error::musora-translate gave no commit token: {e}");
                    ExitCode::FAILURE
                }
            };
        }
    }
    let Some(a) = parse(&args) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    if !a.sync {
        return match check(&a) {
            Ok(p) if p.is_empty() => ExitCode::SUCCESS,
            Ok(p) => {
                p.iter().for_each(|p| eprintln!("{p}"));
                ExitCode::FAILURE
            }
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        };
    }
    let http = match token() {
        Ok(token) => Http::new(&a.url, token),
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    match sync(&http, &a) {
        Ok(summary) => {
            println!("{summary}");
            if let Ok(path) = std::env::var("GITHUB_STEP_SUMMARY") {
                let _ = std::fs::OpenOptions::new()
                    .append(true)
                    .open(path)
                    .and_then(|mut f| std::io::Write::write_all(&mut f, summary.as_bytes()));
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn parses_sync_and_check_and_refuses_the_rest() {
        let a = parse(&args(
            "sync --url https://t/ --app mpb --source lang/en --target lang/{locale} --locale es=es-419 --format laravel-php",
        ))
        .unwrap();
        assert_eq!(
            (a.url.as_str(), a.timeout, a.instrument.as_str()),
            ("https://t", 900, "all")
        );
        assert_eq!(a.locales, [("es".to_string(), "es-419".to_string())]);
        assert!(parse(&args(
            "check --source a --target b/{locale} --locale es=es-419 --format json"
        ))
        .is_some());
        for bad in [
            "check --source a --target b/{locale} --locale es=es-419 --format json --url x",
            "check --source a --target b --locale es=es-419 --format json",
            "check --source a --target b/{locale} --format json",
            "check --source a --target b/{locale} --locale es --format json",
            "check --source a --target b/{locale} --locale es=es-419 --format yaml",
            "sync --source a --target b/{locale} --locale es=es-419 --format json",
            "push --source a",
        ] {
            assert_eq!(parse(&args(bad)), None, "{bad}");
        }
    }

    /// The service: answers each GET from `gets` in turn (the last one repeats), records what was sent.
    /// While `away` has any, each request of any kind takes its next one instead.
    struct Fake {
        away: RefCell<Vec<Reply>>,
        tries: RefCell<u64>,
        said: RefCell<Vec<String>>,
        token: Reply,
        posts: RefCell<Vec<Value>>,
        gets: RefCell<Vec<Value>>,
        slept: RefCell<u64>,
        post_status: u16,
    }

    impl Fake {
        fn new(gets: Vec<Value>) -> Self {
            Fake {
                away: RefCell::default(),
                tries: RefCell::default(),
                said: RefCell::default(),
                token: Ok((200, json!({ "token": "ghs_secret" }))),
                posts: RefCell::default(),
                gets: RefCell::new(gets),
                slept: RefCell::default(),
                post_status: 202,
            }
        }

        /// The next failure to answer with, if any is left.
        fn next_away(&self) -> Option<Reply> {
            *self.tries.borrow_mut() += 1;
            let mut away = self.away.borrow_mut();
            (!away.is_empty()).then(|| away.remove(0))
        }
    }

    impl Service for Fake {
        fn post(&self, body: &Value) -> Reply {
            if let Some(reply) = self.next_away() {
                return reply;
            }
            self.posts.borrow_mut().push(body.clone());
            Ok((self.post_status, json!({})))
        }
        fn get(&self, _: &[(&str, &str)]) -> Reply {
            if let Some(reply) = self.next_away() {
                return reply;
            }
            let mut g = self.gets.borrow_mut();
            Ok((
                200,
                if g.len() > 1 {
                    g.remove(0)
                } else {
                    g[0].clone()
                },
            ))
        }
        fn sleep(&self, d: Duration) {
            *self.slept.borrow_mut() += d.as_secs();
        }
        fn commit_token(&self) -> Reply {
            self.next_away().unwrap_or_else(|| copy(&self.token))
        }
        fn now(&self) -> Duration {
            Duration::from_secs(*self.slept.borrow())
        }
        fn say(&self, line: &str) {
            self.said.borrow_mut().push(line.into());
        }
    }

    fn copy(reply: &Reply) -> Reply {
        match reply {
            Ok(answer) => Ok(answer.clone()),
            Err(Failed::Away(e)) => Err(Failed::Away(e.clone())),
            Err(Failed::Other(e)) => Err(Failed::Other(e.clone())),
        }
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("translate-sync-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn s(key: &str, status: &str, es: Option<&str>) -> Value {
        json!({ "key": key, "status": status, "es": es })
    }

    #[test]
    fn sync_waits_for_pending_writes_served_texts_and_deletes_orphans() {
        let root = tmp("sync");
        std::fs::create_dir_all(root.join("en/sub")).unwrap();
        std::fs::write(
            root.join("en/app.json"),
            r#"{"hi":"Hello :name","bye":"Bye","n":1}"#,
        )
        .unwrap();
        std::fs::write(root.join("en/sub/x.json"), r#"{"a":{"b":"Deep"}}"#).unwrap();
        std::fs::create_dir_all(root.join("es")).unwrap();
        std::fs::write(root.join("es/gone.json"), "{}").unwrap();
        let a = parse(
            &[
                args("sync --url https://t --app mpb --locale es=es-419 --format json --source"),
                vec![
                    root.join("en").display().to_string(),
                    "--target".into(),
                    root.join("{locale}").display().to_string(),
                ],
            ]
            .concat(),
        )
        .unwrap();
        let fake = Fake::new(vec![
            json!({ "pending": 1, "strings": [s("app.hi", "pending", None)] }),
            json!({ "pending": 0, "strings": [
                s("app.hi", "machine", Some("Hola :name")),
                json!({ "key": "app.bye", "status": "flagged", "es": null, "flags": [{"check": "length"}] }),
                s("sub/x.a.b", "approved", Some("Profundo")),
            ] }),
        ]);
        let summary = sync(&fake, &a).unwrap();
        let posted = &fake.posts.borrow()[0];
        assert_eq!(
            (posted["app"].as_str(), posted["lang"].as_str()),
            (Some("mpb"), Some("es-419"))
        );
        let keys: Vec<&str> = posted["strings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["key"].as_str().unwrap())
            .collect();
        assert_eq!(keys, ["app.hi", "app.bye", "sub/x.a.b"]);
        assert_eq!(*fake.slept.borrow(), 10);
        assert_eq!(
            std::fs::read_to_string(root.join("es/app.json")).unwrap(),
            "{\n  \"hi\": \"Hola :name\",\n  \"n\": 1\n}\n"
        );
        assert!(std::fs::read_to_string(root.join("es/sub/x.json"))
            .unwrap()
            .contains("Profundo"));
        assert!(!root.join("es/gone.json").exists());
        assert!(
            summary.contains("2 of 3 texts translated; 0 pending, 1 flagged"),
            "{summary}"
        );
        assert!(summary.contains("flagged `app.bye`"), "{summary}");
        assert!(check(&a).unwrap().is_empty());

        std::fs::write(root.join("es/app.json"), r#"{"hi":"x","extra":"y"}"#).unwrap();
        std::fs::write(root.join("es/stray.json"), "{}").unwrap();
        let problems = check(&a).unwrap();
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].ends_with(&format!(
            "app.extra is not in {}",
            root.join("en/app.json").display()
        )));
        assert!(problems[1].contains("no source file"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sync_gives_up_waiting_at_the_timeout_and_writes_what_is_served() {
        let root = tmp("timeout");
        std::fs::create_dir_all(root.join("en")).unwrap();
        std::fs::write(root.join("en/app.json"), r#"{"hi":"Hello"}"#).unwrap();
        let a = parse(&[
            args("sync --url https://t --app mpb --locale es=es-419 --format json --timeout 30 --source"),
            vec![root.join("en").display().to_string(), "--target".into(), root.join("{locale}").display().to_string()],
        ]
        .concat())
        .unwrap();
        let fake = Fake::new(vec![
            json!({ "pending": 1, "strings": [s("app.hi", "pending", None)] }),
        ]);
        let summary = sync(&fake, &a).unwrap();
        assert_eq!(*fake.slept.borrow(), 30);
        assert_eq!(
            std::fs::read_to_string(root.join("es/app.json")).unwrap(),
            "{}\n"
        );
        assert!(
            summary.contains("0 of 1 texts translated; 1 pending"),
            "{summary}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sync_fails_on_a_refused_post() {
        let root = tmp("refused");
        std::fs::create_dir_all(root.join("en")).unwrap();
        std::fs::write(root.join("en/app.json"), r#"{"hi":"Hello"}"#).unwrap();
        let a = parse(
            &[
                args("sync --url https://t --app mpb --locale es=es-419 --format json --source"),
                vec![
                    root.join("en").display().to_string(),
                    "--target".into(),
                    root.join("{locale}").display().to_string(),
                ],
            ]
            .concat(),
        )
        .unwrap();
        let mut fake = Fake::new(vec![json!({})]);
        fake.post_status = 403;
        assert_eq!(sync(&fake, &a).unwrap_err(), "POST /v1/strings: 403 {}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_single_source_file_is_translated_file_to_file() {
        let root = tmp("single");
        std::fs::create_dir_all(root.join("locales")).unwrap();
        std::fs::write(
            root.join("locales/en.json"),
            r#"{"home":"Home","help":{"email":"Email {{name}}"},"months":["Jan","Feb"]}"#,
        )
        .unwrap();
        std::fs::write(root.join("locales/es.json"), r#"{"old":"Viejo"}"#).unwrap();
        let a = parse(&[
            args("sync --url https://t --app musoraapp --locale es=es-419 --format json --source"),
            vec![
                root.join("locales/en.json").display().to_string(),
                "--target".into(),
                root.join("locales/{locale}.json").display().to_string(),
            ],
        ]
        .concat())
        .unwrap();
        assert!(single(&a));
        let fake = Fake::new(vec![json!({ "pending": 0, "strings": [
            s("home", "machine", Some("Inicio")),
            s("help.email", "machine", Some("Correo {{name}}")),
            s("months.0", "machine", Some("ene")),
            s("months.1", "machine", Some("feb")),
        ] })]);
        let summary = sync(&fake, &a).unwrap();
        let posted = &fake.posts.borrow()[0];
        assert_eq!(posted["strings"][1]["key"], "help.email");
        assert_eq!(
            posted["strings"][1]["file"],
            root.join("locales/en.json").display().to_string()
        );
        assert_eq!(
            std::fs::read_to_string(root.join("locales/es.json")).unwrap(),
            "{\n  \"home\": \"Inicio\",\n  \"help\": {\n    \"email\": \"Correo {{name}}\"\n  },\n  \"months\": [\n    \"ene\",\n    \"feb\"\n  ]\n}\n"
        );
        assert!(root.join("locales/en.json").exists());
        assert!(summary.contains("4 of 4 texts translated"), "{summary}");
        assert!(check(&a).unwrap().is_empty());
        std::fs::write(root.join("locales/es.json"), r#"{"stray":"x"}"#).unwrap();
        assert_eq!(check(&a).unwrap().len(), 1);
        assert!(parse(&args(
            "check --source locales/en.json --target locales/{locale} --locale es=es-419 --format json"
        ))
        .is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_key_longer_than_the_service_takes_is_sent_as_a_fingerprint_and_written_back_whole() {
        let root = tmp("long");
        std::fs::create_dir_all(root.join("locale")).unwrap();
        let (long, flagged) = ("a".repeat(300), format!("b{}", "é".repeat(299)));
        std::fs::write(
            root.join("locale/en.json"),
            format!(r#"{{"home":"Home","{long}":"Long","{flagged}":"Flagged"}}"#),
        )
        .unwrap();
        let a = parse(
            &[
                args("sync --url https://t --app mpf --locale es=es-419 --format json --source"),
                vec![
                    root.join("locale/en.json").display().to_string(),
                    "--target".into(),
                    root.join("locale/{locale}.json").display().to_string(),
                ],
            ]
            .concat(),
        )
        .unwrap();
        let sent = |k: &str| {
            let hash = hex::encode(Sha256::digest(k.as_bytes()));
            format!(
                "{}~{}",
                k.chars().take(200).collect::<String>(),
                &hash[..16]
            )
        };
        let fake = Fake::new(vec![json!({ "pending": 0, "strings": [
            s("home", "machine", Some("Inicio")),
            s(&sent(&long), "machine", Some("Largo")),
            json!({ "key": sent(&flagged), "status": "flagged", "es": null, "flags": [{"check": "length"}] }),
        ] })]);
        let summary = sync(&fake, &a).unwrap();
        let posted: Vec<String> = fake.posts.borrow()[0]["strings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["key"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(posted, ["home".to_string(), sent(&long), sent(&flagged)]);
        assert!(posted.iter().all(|k| k.encode_utf16().count() <= 255));
        assert_eq!(
            std::fs::read_to_string(root.join("locale/es.json")).unwrap(),
            format!("{{\n  \"home\": \"Inicio\",\n  \"{long}\": \"Largo\"\n}}\n")
        );
        assert!(
            summary.contains("2 of 3 texts translated; 0 pending, 1 flagged"),
            "{summary}"
        );
        assert!(
            summary.contains(&format!("flagged `{flagged}`")),
            "{summary}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_service_key_counts_utf16_units_as_the_service_does() {
        let fits = "a".repeat(255);
        assert_eq!(service_key(&fits), fits);
        let emoji = "😀".repeat(128);
        let sent = service_key(&emoji);
        let (start, hash) = sent.rsplit_once('~').unwrap();
        assert_eq!((start, hash.len()), ("😀".repeat(100).as_str(), 16));
        let split = format!("{}😀b{}", "a".repeat(199), "c".repeat(60));
        assert_eq!(
            service_key(&split).split_once('~').unwrap().0,
            "a".repeat(199)
        );
        assert_ne!(service_key(&format!("{split}x")), service_key(&split));
    }

    #[test]
    fn keys_start_with_the_file_path_without_its_extension() {
        assert_eq!(prefix(Path::new("validation.php")), "validation");
        assert_eq!(prefix(Path::new("sub/my.file.json")), "sub/my\\.file");
    }

    /// The three requests, each as a call that says how it ended.
    type Call = fn(&Fake) -> Result<(), String>;
    const CALLS: [(&str, Call); 3] = [
        ("POST /v1/strings", |f| {
            retry(f, "POST /v1/strings", || f.post(&json!({}))).map(|_| ())
        }),
        ("GET /v1/strings", |f| {
            retry(f, "GET /v1/strings", || f.get(&[])).map(|_| ())
        }),
        ("POST /v1/github-token", |f| commit_token(f).map(|_| ())),
    ];

    fn away() -> [Reply; 4] {
        [
            Err(Failed::Away("no answer: refused".into())),
            Ok((502, json!({}))),
            Ok((503, json!({ "message": "Service Unavailable" }))),
            Ok((504, json!({}))),
        ]
    }

    #[test]
    fn every_request_is_repeated_each_30_seconds_while_the_service_is_away() {
        for (what, call) in CALLS {
            let fake = Fake::new(vec![json!({ "strings": [] })]);
            fake.away.borrow_mut().extend(away());
            assert_eq!(call(&fake), Ok(()), "{what}");
            assert_eq!((*fake.tries.borrow(), *fake.slept.borrow()), (5, 120));
            let said = fake.said.borrow();
            assert_eq!(said.len(), 4);
            assert_eq!(
                said[2],
                format!("{what}: the service is away (503 {{\"message\":\"Service Unavailable\"}}), trying again in 30 seconds")
            );
            assert!(!said.concat().contains("ghs_secret"));
        }
    }

    #[test]
    fn a_request_fails_after_five_minutes_with_the_last_answer() {
        for (what, call) in CALLS {
            for reply in away() {
                let fake = Fake::new(vec![json!({})]);
                fake.away.borrow_mut().extend((0..50).map(|_| copy(&reply)));
                let why = match &reply {
                    Ok((status, res)) => format!("{status} {res}"),
                    Err(Failed::Away(e) | Failed::Other(e)) => e.clone(),
                };
                assert_eq!(
                    call(&fake),
                    Err(format!(
                        "{what}: {why} (the service was away for 5 minutes)"
                    ))
                );
                assert_eq!((*fake.tries.borrow(), *fake.slept.borrow()), (11, 300));
            }
        }
    }

    #[test]
    fn a_refusal_fails_at_once_with_its_message() {
        let a = parse(&args(
            "sync --url https://t --app mpb --source en --target {locale} --locale es=es-419 --format json",
        ))
        .unwrap();
        let strings = [("k".to_string(), "Hi".to_string(), "en/k".to_string())];
        for status in [400, 401, 403, 404, 500] {
            let refusal = || Ok((status, json!({ "error": "no" })));
            // The first request is the POST, the second the GET.
            for (ok, what) in [(0, "POST /v1/strings"), (1, "GET /v1/strings")] {
                let fake = Fake::new(vec![json!({})]);
                fake.away
                    .borrow_mut()
                    .extend((0..ok).map(|_| Ok((202, json!({})))));
                fake.away.borrow_mut().push(refusal());
                assert_eq!(
                    translate(&fake, &a, "es-419", &strings).unwrap_err(),
                    format!("{what}: {status} {{\"error\":\"no\"}}")
                );
                assert_eq!((*fake.tries.borrow(), *fake.slept.borrow()), (ok + 1, 0));
            }
            let mut fake = Fake::new(vec![]);
            fake.token = refusal();
            assert_eq!(
                commit_token(&fake).unwrap_err(),
                format!("POST /v1/github-token: {status} {{\"error\":\"no\"}}")
            );
            assert_eq!((*fake.tries.borrow(), *fake.slept.borrow()), (1, 0));
        }
        let mut fake = Fake::new(vec![]);
        fake.token = Err(Failed::Other("bad address".into()));
        assert_eq!(
            commit_token(&fake).unwrap_err(),
            "POST /v1/github-token: bad address"
        );
        assert_eq!(*fake.slept.borrow(), 0);
    }

    #[test]
    fn time_the_service_was_away_does_not_shorten_the_wait_for_translations() {
        let a = parse(&args(
            "sync --url https://t --app mpb --source en --target {locale} --locale es=es-419 --format json --timeout 30",
        ))
        .unwrap();
        let strings = [("k".to_string(), "Hi".to_string(), "en/k".to_string())];
        let fake = Fake::new(vec![json!({ "strings": [s("k", "pending", None)] })]);
        // The POST goes through, then the first poll finds the service away for 60 seconds.
        *fake.away.borrow_mut() = vec![
            Ok((202, json!({}))),
            Ok((503, json!({}))),
            Ok((503, json!({}))),
        ];
        let got = translate(&fake, &a, "es-419", &strings).unwrap();
        assert_eq!(got["k"].status, "pending");
        assert_eq!(*fake.slept.borrow(), 60 + 30);
    }

    /// Answers one connection after another with `answers` (status, body); gives its address and what it was sent.
    fn server(answers: Vec<(u16, &'static str)>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let served = std::thread::spawn(move || {
            let mut got = vec![];
            for (status, body) in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut head, mut length) = (String::new(), 0);
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    let line = line.to_lowercase();
                    if let Some(n) = line.strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap();
                    }
                    head += &line;
                }
                reader.read_exact(&mut vec![0; length]).unwrap();
                got.push(head);
                write!(
                    stream,
                    "HTTP/1.1 {status} x\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
            got
        });
        (url, served)
    }

    fn github(url: &str, fresh: Duration) -> Token {
        Token::Github {
            request_url: format!("{url}/oidc?api-version=2"),
            request_token: "ask".into(),
            fresh,
            current: RefCell::default(),
        }
    }

    #[test]
    fn github_sign_in_token_is_reused_while_fresh_and_replaced_after() {
        let (url, served) = server(vec![
            (200, r#"{"value":"one"}"#),
            (200, r#"{"strings":[]}"#),
            (200, r#"{"strings":[]}"#),
        ]);
        let http = Http::new(&url, github(&url, FRESH));
        assert_eq!(http.get(&[("app", "a")]).unwrap().0, 200);
        assert_eq!(http.get(&[("app", "a")]).unwrap().0, 200);
        let got = served.join().unwrap();
        assert!(got[0].starts_with("get /oidc?api-version=2&audience=http"));
        assert!(got[0].contains("authorization: bearer ask"));
        assert!(got[1].contains("authorization: bearer one"));
        assert!(got[2].contains("authorization: bearer one"));

        let (url, served) = server(vec![
            (200, r#"{"value":"one"}"#),
            (503, "{}"),
            (200, r#"{"value":"two"}"#),
            (200, r#"{"token":"t"}"#),
        ]);
        let http = Http::new(&url, github(&url, Duration::ZERO));
        assert_eq!(http.commit_token(), Ok((503, json!({}))));
        assert_eq!(http.commit_token(), Ok((200, json!({ "token": "t" }))));
        let got = served.join().unwrap();
        assert!(got[1].starts_with("post /v1/github-token"));
        assert!(got[1].contains("authorization: bearer one"));
        assert!(got[3].contains("authorization: bearer two"));
    }

    #[test]
    fn a_lost_connection_is_away_and_a_bad_address_is_not() {
        let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", gone.local_addr().unwrap());
        drop(gone);
        let given = || Token::Given("tr_secret".into());
        let Err(Failed::Away(why)) = Http::new(&url, given()).get(&[]) else {
            panic!("not away");
        };
        assert!(why.contains("refused"), "{why}");
        let slow = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut http = Http::new(&format!("http://{}", slow.local_addr().unwrap()), given());
        http.client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_millis(50))
            .build()
            .unwrap();
        assert_eq!(http.get(&[]), Err(Failed::Away("timed out".into())));
        assert!(matches!(
            Http::new("no address", given()).get(&[]),
            Err(Failed::Other(_))
        ));
    }

    #[test]
    fn github_refusing_a_sign_in_token_is_told_apart_from_it_being_away() {
        for (status, body, want) in [
            (
                503,
                "secret",
                Failed::Away("GitHub gave no sign-in token: 503".into()),
            ),
            (
                403,
                "secret",
                Failed::Other("GitHub gave no sign-in token: 403".into()),
            ),
            (
                200,
                "secret",
                Failed::Other("GitHub gave no sign-in token: 200".into()),
            ),
        ] {
            let (url, served) = server(vec![(status, body)]);
            assert_eq!(
                Http::new(&url, github(&url, FRESH)).commit_token(),
                Err(want)
            );
            served.join().unwrap();
        }
    }

    #[test]
    fn a_given_token_comes_first_and_none_at_all_is_refused() {
        let env = |set: &'static [&'static str]| {
            Token::from_env(move |name| {
                let empty = name == "TRANSLATE_TOKEN" && !set.contains(&name);
                (empty || set.contains(&name))
                    .then(|| if empty { String::new() } else { name.into() })
            })
        };
        assert!(matches!(env(&["TRANSLATE_TOKEN"]), Ok(Token::Given(_))));
        assert!(matches!(
            env(&[
                "TRANSLATE_TOKEN",
                "ACTIONS_ID_TOKEN_REQUEST_URL",
                "ACTIONS_ID_TOKEN_REQUEST_TOKEN"
            ]),
            Ok(Token::Given(_))
        ));
        assert!(matches!(
            env(&[
                "ACTIONS_ID_TOKEN_REQUEST_URL",
                "ACTIONS_ID_TOKEN_REQUEST_TOKEN"
            ]),
            Ok(Token::Github { .. })
        ));
        assert!(env(&[]).err().unwrap().contains("id-token: write"));
    }
}
