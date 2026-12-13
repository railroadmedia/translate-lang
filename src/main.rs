//! Translates an app repo's lang files through the service, for the `translate-lang` action
//! (this repo's `action.yml`), or by hand with musora-translate's `bin/sync`:
//! `translate-sync sync --url <service> --app <app> --source lang/en --target 'lang/{locale}' --locale es=es-419
//!   --format laravel-php|json [--instrument all] [--timeout 900]` sends every English text under `--source` to
//!   `POST /v1/strings` (keys are the file's path without extension, then the dotted path in it; one over 255
//!   characters goes as a fingerprint, `service_key`), waits on
//!   `GET /v1/strings` while any is pending, and writes each locale's files under `--target`: the same files and order,
//!   each text that has a served translation, and nothing for the rest, so the app falls back to English for them.
//!   Target files without a source are deleted. The token is TRANSLATE_TOKEN (a GitHub OIDC token or a `tr_` one).
//! `translate-sync check --source … --target … --locale … --format …` is the parity check, without the service: every
//!   target file has a source file and no key the source lacks.
//! `--source` may also be one file (`locales/en.json`, with `--target 'locales/{locale}.json'`), for apps that keep a
//!   single file per locale: then keys are the dotted path alone.
//! A Laravel file is read through `php` (it is code); JSON is read as it is.

mod tree;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, ExitCode};
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tree::Node;

const USAGE: &str = "usage: translate-sync sync --url <service> --app <app> --source <dir or file>
         --target <dir or file with {locale}>
         --locale <dir locale>=<service lang>… --format laravel-php|json [--instrument <i>] [--timeout <seconds>]
       translate-sync check --source <dir or file> --target <dir or file with {locale}> --locale <dir locale>=<service lang>…
         --format laravel-php|json";
/// The most strings `POST /v1/strings` takes at once.
const BATCH: usize = 1000;
/// The longest English the service takes.
const MAX_EN: usize = 5000;
/// The longest key the service takes, in UTF-16 units as it counts them.
const MAX_KEY: usize = 255;
const POLL: Duration = Duration::from_secs(10);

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

/// The service, behind a trait so the flow can be tested without it.
trait Service {
    fn post(&self, body: &Value) -> Result<(u16, Value), String>;
    fn get(&self, query: &[(&str, &str)]) -> Result<(u16, Value), String>;
    fn sleep(&self, d: Duration);
}

struct Http {
    client: reqwest::blocking::Client,
    url: String,
    token: String,
}

fn answer(res: reqwest::Result<reqwest::blocking::Response>) -> Result<(u16, Value), String> {
    let res = res.map_err(|e| e.to_string())?;
    let status = res.status().as_u16();
    let text = res.text().map_err(|e| e.to_string())?;
    Ok((
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    ))
}

impl Service for Http {
    fn post(&self, body: &Value) -> Result<(u16, Value), String> {
        answer(
            self.client
                .post(format!("{}/v1/strings", self.url))
                .bearer_auth(&self.token)
                .json(body)
                .send(),
        )
    }
    fn get(&self, query: &[(&str, &str)]) -> Result<(u16, Value), String> {
        answer(
            self.client
                .get(format!("{}/v1/strings", self.url))
                .bearer_auth(&self.token)
                .query(query)
                .send(),
        )
    }
    fn sleep(&self, d: Duration) {
        std::thread::sleep(d)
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
        let mut tries = 0;
        loop {
            match svc.post(&body)? {
                (200 | 202, _) => break,
                (503, _) if tries < 3 => {
                    tries += 1;
                    svc.sleep(POLL);
                }
                (status, res) => return Err(format!("POST /v1/strings: {status} {res}")),
            }
        }
    }
    let mut waited = 0;
    loop {
        let (status, res) = svc.get(&[("app", &a.app), ("lang", lang)])?;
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
        eprintln!("{lang}: {pending} pending");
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
    let Ok(token) = std::env::var("TRANSLATE_TOKEN") else {
        eprintln!("TRANSLATE_TOKEN is not set");
        return ExitCode::FAILURE;
    };
    let http = Http {
        client: reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .expect("an HTTP client"),
        url: a.url.clone(),
        token,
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
    use std::cell::RefCell;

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
    struct Fake {
        posts: RefCell<Vec<Value>>,
        gets: RefCell<Vec<Value>>,
        slept: RefCell<u64>,
        post_status: u16,
    }

    impl Fake {
        fn new(gets: Vec<Value>) -> Self {
            Fake {
                posts: RefCell::default(),
                gets: RefCell::new(gets),
                slept: RefCell::default(),
                post_status: 202,
            }
        }
    }

    impl Service for Fake {
        fn post(&self, body: &Value) -> Result<(u16, Value), String> {
            self.posts.borrow_mut().push(body.clone());
            Ok((self.post_status, json!({})))
        }
        fn get(&self, _: &[(&str, &str)]) -> Result<(u16, Value), String> {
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
}
