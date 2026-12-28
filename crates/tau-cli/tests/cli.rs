//! The `tau` binary itself, run on a scripted model in a scratch home: print mode, RPC mode,
//! what counts as a command, sessions on disk, and the flags that are refused.

#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

/// A scratch home and project. Nothing outside it is read or written.
struct Sandbox {
    root: tempfile::TempDir,
}

struct Run {
    status: i32,
    stdout: String,
    stderr: String,
}

impl Sandbox {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("project")).unwrap();
        Self { root }
    }

    /// The project directory as Tau records it. Canonicalizing is what the program does to find
    /// a place; the plain spelling is what it keeps, and on Windows the two differ by a `\\?\\`
    /// prefix. A test that compares what a session says about its directory has to compare against
    /// the spelling the session was written with, or it is asserting a detail of the platform.
    fn project(&self) -> PathBuf {
        tau_coding::fsutil::plain_path(&self.root.path().join("project").canonicalize().unwrap())
    }

    /// The Tau home the sandboxed run is given, which is where its `config.toml` has to be for the
    /// run to read it.
    fn tau_home(&self) -> PathBuf {
        self.root.path().join("user/.tau")
    }

    /// `tau` in the project, driven by a script given as JSON: what a test wants the provider to
    /// have *reported* (usage, a stop reason) cannot be said with a list of answer texts.
    fn command_with_script(&self, script: &str, arguments: &[&str]) -> Command {
        let path = self.root.path().join("script.json");
        // Write only when the file does not already say this. A test that spawns several programs
        // builds their commands in turn, and each `write` truncates the one path before refilling it
        // -- so a child that starts between two of them can read an empty file and die with
        // `invalid fake provider script: EOF while parsing a value at line 1 column 0`, which is a
        // story about the test harness and not about the thing under test. `ubuntu-latest` found it;
        // a machine fast enough to finish each write before the next spawn never does.
        if std::fs::read_to_string(&path).ok().as_deref() != Some(script) {
            std::fs::write(&path, script).unwrap();
        }
        let mut command = Command::new(env!("CARGO_BIN_EXE_tau"));
        command
            .args(arguments)
            .current_dir(self.project())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.path().join("user"))
            .env("TAU_HOME", self.root.path().join("user/.tau"))
            .env("TAU_NO_HANDOVER", "1")
            .env("TAU_FAKE_PROVIDER", &path);
        // Winsock needs the Windows system directory even for a loopback HTTP client. The
        // sandbox deliberately clears the rest of the environment so tests stay isolated.
        #[cfg(windows)]
        for name in ["SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
    }

    /// `tau` in the project, with the model's scripted turns, not started yet.
    fn command(&self, answers: &[&str], arguments: &[&str]) -> Command {
        let turns: Vec<Value> = answers.iter().map(|text| serde_json::json!({"text": text})).collect();
        self.command_with_script(&serde_json::to_string(&turns).unwrap(), arguments)
    }

    /// Run `tau` in the project. `answers` are the model's scripted turns; `piped` is
    /// standard input, which is closed when there is none.
    fn tau(&self, answers: &[&str], arguments: &[&str], piped: Option<&str>) -> Run {
        let mut command = self.command(answers, arguments);
        command.stdin(if piped.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        if let Some(piped) = piped {
            child.stdin.take().unwrap().write_all(piped.as_bytes()).unwrap();
        }
        let output = child.wait_with_output().unwrap();
        Run {
            status: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// Run `tau` with a script of JSON turns, so the figures a provider reported are the test's.
    fn tau_scripted(&self, script: &str, arguments: &[&str]) -> Run {
        let output = self.command_with_script(script, arguments).stdin(Stdio::null()).output().unwrap();
        Run {
            status: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    fn sessions(&self) -> Vec<Value> {
        let listed = self.tau(&[], &["sessions", "--json"], None);
        assert_eq!(listed.status, 0, "{}", listed.stderr);
        serde_json::from_str(&listed.stdout).unwrap()
    }
}

fn mock_local_server(replies: Vec<String>) -> (String, std::thread::JoinHandle<Vec<String>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for body in replies {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(std::time::Duration::from_secs(4))).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut length = 0;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header == "\r\n" || header.is_empty() {
                    break;
                }
                if let Some((name, value)) = header.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut request_body = vec![0; length];
            reader.read_exact(&mut request_body).unwrap();
            requests.push(line.trim().to_owned());
            let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
            stream.write_all(response.as_bytes()).unwrap();
        }
        requests
    });
    (endpoint, server)
}

#[test]
fn a_prompt_option_that_names_a_missing_file_says_it_used_the_text() {
    // The option takes text or the path of a file, and reading a file is opportunistic: a typo is
    // not an error, the value becomes prompt text. That is the rule, and it is also almost always a
    // mistake, so the swap is said rather than left for someone to find in a one-line prompt that
    // reads like a path.
    let sandbox = Sandbox::new();
    let missed = sandbox.tau(&["the answer"], &["-p", "--system-prompt", "./nope.md", "/system"], None);
    assert_eq!(missed.status, 0, "{}", missed.stderr);
    assert!(missed.stderr.contains("./nope.md is not a file"), "{:?}", missed.stderr);
    assert!(missed.stderr.contains("prompt text itself"), "{:?}", missed.stderr);
    assert!(missed.stdout.contains("./nope.md"), "the text was used, as said: {}", missed.stdout);

    // The other flag of the same shape names itself, not this one.
    let appended = sandbox.tau(&["the answer"], &["-p", "--append-system-prompt", "./nope.md", "/system"], None);
    assert!(appended.stderr.contains("--append-system-prompt ./nope.md is not a file"), "{:?}", appended.stderr);

    // Prompt text that mentions a path is text, and gets nothing said about it.
    let quiet = sandbox.tau(&["the answer"], &["-p", "--system-prompt", "read docs/guides/tui.md first", "/system"], None);
    assert_eq!(quiet.status, 0, "{}", quiet.stderr);
    assert!(quiet.stderr.is_empty(), "no warning for text that merely mentions a path: {:?}", quiet.stderr);

    // A file that is there is read, and silently.
    std::fs::write(sandbox.project().join("prompt.md"), "From the file: always answer in haiku.").unwrap();
    let read = sandbox.tau(&["the answer"], &["-p", "--system-prompt", "prompt.md", "/system"], None);
    assert!(read.stderr.is_empty(), "{:?}", read.stderr);
    assert!(read.stdout.contains("always answer in haiku"), "{}", read.stdout);
}

#[test]
fn local_setup_checks_an_inference_only_server() {
    let (endpoint, server) = mock_local_server(vec![r#"{"role":"model"}"#.to_owned(), r#"{"data":[{"id":"fixture.gguf","context_length":16000}]}"#.to_owned()]);
    let sandbox = Sandbox::new();
    std::fs::create_dir_all(sandbox.tau_home()).unwrap();
    std::fs::write(sandbox.tau_home().join("config.toml"), format!("llama_base_url = \"{endpoint}\"\n")).unwrap();
    let run = sandbox.tau(&[], &["local", "setup"], Some("\n"));
    assert_eq!(run.status, 0, "stdout: {}\nstderr: {}", run.stdout, run.stderr);
    assert!(run.stdout.contains("fixture.gguf"), "{}", run.stdout);
    assert!(run.stdout.contains("inference-only"), "{}", run.stdout);
    assert!(run.stdout.contains("Next steps"), "{}", run.stdout);
    assert_eq!(server.join().unwrap(), ["GET /props HTTP/1.1", "GET /v1/models HTTP/1.1"]);
}

#[test]
fn local_setup_watches_a_confirmed_download_without_repeating_it() {
    let props = r#"{"role":"router","build_info":"b10000-abc"}"#.to_owned();
    let empty = r#"{"data":[]}"#.to_owned();
    let downloading = r#"{"data":[{"id":"owner/model:Q4_K_M","status":{"value":"downloading","progress":{"shard":{"done":1024,"total":2048}}}}]}"#.to_owned();
    let unloaded = r#"{"data":[{"id":"owner/model:Q4_K_M","status":{"value":"unloaded"}}]}"#.to_owned();
    let (endpoint, server) = mock_local_server(vec![
        props.clone(),
        empty.clone(),
        props.clone(),
        empty,
        r#"{"success":true}"#.to_owned(),
        props.clone(),
        downloading,
        props.clone(),
        unloaded,
    ]);
    let sandbox = Sandbox::new();
    std::fs::create_dir_all(sandbox.tau_home()).unwrap();
    std::fs::write(sandbox.tau_home().join("config.toml"), format!("llama_base_url = \"{endpoint}\"\n")).unwrap();
    let run = sandbox.tau(&[], &["local", "setup", "--yes"], Some("\ny\nowner/model:Q4_K_M\n"));
    assert_eq!(run.status, 0, "stdout: {}\nstderr: {}", run.stdout, run.stderr);
    assert!(run.stdout.contains("50% · 1.0 KiB / 2.0 KiB"), "{}", run.stdout);
    assert!(run.stdout.contains("owner/model:Q4_K_M  unloaded"), "{}", run.stdout);
    let requests = server.join().unwrap();
    assert_eq!(requests.iter().filter(|line| line.starts_with("POST ")).count(), 1, "{requests:?}");
}

#[test]
fn local_setup_refuses_offline_mode_before_asking_for_input() {
    let sandbox = Sandbox::new();
    let run = sandbox.tau(&[], &["local", "setup", "--offline"], None);
    assert_eq!(run.status, 1, "{}", run.stderr);
    assert!(run.stderr.contains("offline mode"), "{}", run.stderr);
    assert!(!run.stdout.contains("Server URL"), "an offline setup must not start a prompt: {}", run.stdout);
}

#[test]
fn doctor_names_the_files_it_refuses_to_write_over() {
    // The writers stop rather than replace a file they cannot read, which is right once and wrong
    // to keep to oneself: otherwise the person finds out when an install or a login stops.
    let sandbox = Sandbox::new();
    let home = sandbox.tau_home();
    std::fs::create_dir_all(home.join("extensions")).unwrap();
    std::fs::write(home.join("extensions/installed.json"), "{ not json at all").unwrap();
    std::fs::write(home.join("providers.json"), r#"{"version": 99, "providers": []}"#).unwrap();
    let report = sandbox.tau(&[], &["doctor"], None);
    assert_eq!(report.status, 1, "{}", report.stdout);
    assert!(report.stdout.contains("There and unusable"), "{}", report.stdout);
    assert!(report.stdout.contains("installed.json"), "{}", report.stdout);
    assert!(report.stdout.contains("providers.json"), "{}", report.stdout);
    assert_eq!(report.stdout.matches("There and unusable").count(), 2, "{}", report.stdout);
    // The file is left exactly as it was, which is the whole point of the report.
    assert_eq!(std::fs::read_to_string(home.join("extensions/installed.json")).unwrap(), "{ not json at all");
}

#[test]
fn doctor_says_when_the_sessions_folder_cannot_be_read_instead_of_counting_none() {
    // `list_all` answers an empty list for a folder it cannot open, and the count line used to
    // print that empty list as though the person had no sessions.
    let sandbox = Sandbox::new();
    std::fs::create_dir_all(sandbox.tau_home()).unwrap();
    std::fs::write(sandbox.tau_home().join("sessions"), "not a folder").unwrap();
    let report = sandbox.tau(&[], &["doctor"], None);
    assert_eq!(report.status, 1, "{}", report.stdout);
    assert!(report.stdout.contains("is not a folder"), "{}", report.stdout);
    assert!(!report.stdout.contains("0 in this directory"), "the count was not a count: {}", report.stdout);
}

#[test]
fn doctor_says_nothing_about_files_that_are_simply_not_there() {
    // A first run has no providers file, no sessions folder and no extensions record. Crying wolf
    // about those would make the one line that matters look like the rest of the noise.
    let sandbox = Sandbox::new();
    let report = sandbox.tau(&[], &["doctor"], None);
    assert!(!report.stdout.contains("There and unusable"), "{}", report.stdout);
    assert!(!report.stdout.contains("is not a folder"), "{}", report.stdout);
    assert!(!report.stdout.contains("cannot be read"), "{}", report.stdout);
    assert!(report.stdout.contains("Sessions: 0 in this directory, 0 in all"), "{}", report.stdout);
}

#[test]
fn a_thinking_level_typed_wrong_names_the_level_it_meant() {
    // `--thinking` takes one of seven words, and printing all seven at someone who typed one letter
    // wrong is not an answer. A word that resembles nothing still gets the list, because there the
    // list is what is missing.
    let sandbox = Sandbox::new();
    let typo = sandbox.tau(&["hi"], &["-p", "--thinking", "medeum", "hello"], None);
    assert_eq!(typo.status, 1, "stdout:{}\nstderr:{}", typo.stdout, typo.stderr);
    assert!(typo.stderr.contains("Unknown thinking mode: medeum. Did you mean `medium`?"), "{:?}", typo.stderr);
    let far = sandbox.tau(&["hi"], &["-p", "--thinking", "ultra", "hello"], None);
    assert_eq!(far.status, 1, "stdout:{}\nstderr:{}", far.stdout, far.stderr);
    assert!(far.stderr.contains("Available modes: off, minimal, low, medium, high, xhigh, max"), "{:?}", far.stderr);
}

#[test]
fn the_shell_is_asked_for_when_it_was_not_given() {
    // `every_shell_script_offers_every_command_this_binary_has` covers the scripts and
    // `a_shell_that_is_not_one_of_the_shells...` the wrong name. What is left is the command with
    // its argument missing, which has to say which argument it wanted rather than print nothing.
    let sandbox = Sandbox::new();
    let none = sandbox.tau(&[], &["completions"], None);
    assert_eq!(none.status, 2, "stdout: {}\nstderr: {}", none.stdout, none.stderr);
    assert_eq!(none.stdout, "", "a script was printed for no shell at all");
    assert!(none.stderr.contains("<SHELL>"), "{:?}", none.stderr);
}

#[test]
fn update_needs_an_explicit_online_refresh_and_keeps_the_cache_when_refused() {
    let sandbox = Sandbox::new();
    let home = sandbox.root.path().join("user/.tau");
    std::fs::create_dir_all(&home).unwrap();
    let cache = home.join("public-models.json");
    std::fs::write(&cache, "leave this alone").unwrap();
    let bare = sandbox.tau(&[], &["update"], None);
    assert_eq!(bare.status, 1);
    assert!(bare.stderr.contains("no self-update source"));
    let flag = sandbox.tau(&[], &["update", "--models", "--offline"], None);
    assert_eq!(flag.status, 1);
    assert!(flag.stderr.contains("offline mode"));
    let env = sandbox.command(&[], &["update", "--models"]).env("TAU_OFFLINE", "1").output().unwrap();
    assert_eq!(env.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&env.stderr).contains("offline mode"));
    std::fs::write(home.join("config.toml"), "offline = true\n").unwrap();
    let config = sandbox.tau(&[], &["update", "--models"], None);
    assert_eq!(config.status, 1);
    assert!(config.stderr.contains("offline mode"));
    assert_eq!(std::fs::read_to_string(&cache).unwrap(), "leave this alone");
    assert!(!home.join(".public-models.json.lock").exists());
}

/// The text of the user messages a JSON-mode run reports, in order.
fn user_messages(run: &Run) -> Vec<String> {
    let events = run.stdout.lines().map(|line| serde_json::from_str::<Value>(line).unwrap_or_else(|error| panic!("not JSON: {line}: {error}")));
    events
        .filter(|event| event["type"] == "message_end" && event["message"]["role"] == "user")
        .map(|event| match &event["message"]["content"] {
            Value::String(text) => text.clone(),
            blocks => blocks[0]["text"].as_str().unwrap_or_default().to_owned(),
        })
        .collect()
}

fn exists(path: &Path) -> bool {
    path.try_exists().unwrap()
}

/// `-r` takes the name as well as the id, because the name is what a person keeps.
#[test]
fn a_session_opens_by_the_name_it_was_given() {
    let sandbox = Sandbox::new();
    let first = sandbox.tau(&["the first answer"], &["-p", "fix the payments retry"], None);
    assert_eq!(first.status, 0, "{}", first.stderr);
    let listed = sandbox.sessions();
    let id = listed[0]["id"].as_str().unwrap();
    let named = sandbox.tau(&[], &["rename", id, "Payments", "retry"], None);
    assert_eq!(named.status, 0, "{}", named.stderr);

    // The name holds a space, which no id can, so nothing about it can be mistaken for one.
    let again = sandbox.tau(&["the second answer"], &["-r", "Payments retry", "-p", "and now the tests"], None);
    assert_eq!(again.status, 0, "{}", again.stderr);

    // One session, holding both turns: the name opened the file rather than starting a new one.
    let after = sandbox.sessions();
    assert_eq!(after.len(), 1, "{after:?}");
    assert_eq!(after[0]["name"], "Payments retry");
    assert!(after[0]["messageCount"].as_u64().unwrap() >= 4, "the conversation continued: {:?}", after[0]);

    // Case and spacing are remembered, not typed back exactly.
    let sloppy = sandbox.tau(&["the third answer"], &["-r", "  payments   RETRY", "-p", "again"], None);
    assert_eq!(sloppy.status, 0, "{}", sloppy.stderr);
    assert_eq!(sandbox.sessions().len(), 1, "and it is still the same session");

    // A name that is nobody's, and nobody's id either, is refused with the sentence that says what
    // it tried -- which used to be a complaint about session id grammar.
    let missing = sandbox.tau(&[], &["-r", "no such thing", "-p", "hi"], None);
    assert_eq!(missing.status, 1, "{}", missing.stdout);
    assert!(missing.stderr.contains("Unknown session: no such thing"), "{}", missing.stderr);
    assert!(missing.stderr.contains("name it was given"), "the refusal lists what it could have been: {}", missing.stderr);
}

/// A session is archived, brought back, and deleted by the name it was given: the id is what Tau
/// keeps, and the name is what the person does.
#[test]
fn a_session_is_archived_and_deleted_by_the_name_it_was_given() {
    let sandbox = Sandbox::new();
    let first = sandbox.tau(&["an answer"], &["-p", "fix the payments retry"], None);
    assert_eq!(first.status, 0, "{}", first.stderr);
    let id = sandbox.sessions()[0]["id"].as_str().unwrap().to_owned();
    let named = sandbox.tau(&[], &["rename", &id, "Payments", "retry"], None);
    assert_eq!(named.status, 0, "{}", named.stderr);

    // The name opens the archive.
    let archived = sandbox.tau(&[], &["archive", "Payments retry"], None);
    assert_eq!(archived.status, 0, "{}", archived.stderr);
    assert!(archived.stdout.contains("Archived"), "{}", archived.stdout);
    assert!(sandbox.sessions().is_empty(), "it is out of the lists: {:?}", sandbox.sessions());

    // And the name does not delete it behind the archive: the refusal says where it is, which is
    // the sentence an archived id has always got.
    let refused = sandbox.tau(&[], &["delete", "Payments retry", "--yes"], None);
    assert_eq!(refused.status, 1, "{}", refused.stdout);
    assert!(refused.stderr.contains("is archived") && refused.stderr.contains("tau unarchive"), "{:?}", refused.stderr);
    assert_eq!(sandbox.tau(&[], &["sessions", "--archived", "--json"], None).stdout.matches("Payments").count(), 1, "still in the archive");

    // Case and spacing are remembered, not typed back exactly, as `--resume` forgives them.
    let back = sandbox.tau(&[], &["unarchive", "  payments   RETRY"], None);
    assert_eq!(back.status, 0, "{}", back.stderr);
    assert_eq!(sandbox.sessions().len(), 1, "and it came back: {:?}", sandbox.sessions());

    // The wrong state is still named by where the session actually is, for a name as for an id.
    sandbox.tau(&[], &["archive", "Payments retry"], None);
    let twice = sandbox.tau(&[], &["archive", "Payments retry"], None);
    assert_eq!(twice.status, 1, "{}", twice.stdout);
    assert!(twice.stderr.contains("is already archived"), "{:?}", twice.stderr);
    assert!(sandbox.tau(&[], &["unarchive", "Payments retry"], None).status == 0, "and it is still there to unarchive");

    // `tau delete` takes the name, with `--yes` doing the deciding as it does for an id.
    let deleted = sandbox.tau(&[], &["delete", "Payments retry", "--yes"], None);
    assert_eq!(deleted.status, 0, "{}", deleted.stderr);
    assert!(deleted.stdout.contains("Deleted"), "{}", deleted.stdout);
    assert!(sandbox.sessions().is_empty());

    // A name nobody has is refused with the sentence that says what it tried, rather than an
    // complaint about the grammar of session ids.
    let missing = sandbox.tau(&[], &["delete", "no such thing", "--yes"], None);
    assert_eq!(missing.status, 1, "{}", missing.stdout);
    assert!(missing.stderr.contains("No session of this directory is called no such thing"), "{:?}", missing.stderr);
    let missing_archive = sandbox.tau(&[], &["archive", "no such thing"], None);
    assert_eq!(missing_archive.status, 1, "{}", missing_archive.stdout);
    assert!(missing_archive.stderr.contains("No saved session of this directory is called"), "{:?}", missing_archive.stderr);
}

/// Two sessions can be called the same thing, and then a name is not enough to say which. The one
/// command that cannot be undone refuses to choose, and deletes nothing.
#[test]
fn a_name_fitting_two_sessions_deletes_neither_and_archives_neither() {
    let sandbox = Sandbox::new();
    for prompt in ["the first tidy", "the second tidy"] {
        sandbox.tau(&["an answer"], &["-p", prompt], None);
    }
    let ids: Vec<String> = sandbox.sessions().iter().map(|session| session["id"].as_str().unwrap().to_owned()).collect();
    assert_eq!(ids.len(), 2);
    for id in &ids {
        let named = sandbox.tau(&[], &["rename", id, "Tidy up"], None);
        assert_eq!(named.status, 0, "{}", named.stderr);
    }

    let deleted = sandbox.tau(&[], &["delete", "Tidy up", "--yes"], None);
    assert_eq!(deleted.status, 1, "{}", deleted.stdout);
    assert!(deleted.stderr.contains("More than one session is named tidy up"), "{:?}", deleted.stderr);
    assert!(deleted.stderr.contains(&ids[0]) && deleted.stderr.contains(&ids[1]), "the answer names both to choose between: {:?}", deleted.stderr);
    assert_eq!(sandbox.sessions().len(), 2, "nothing was deleted: {:?}", sandbox.sessions());

    // `archive` is reversible, and is refused the same way: the person chooses, not the listing.
    let archived = sandbox.tau(&[], &["archive", "Tidy up"], None);
    assert_eq!(archived.status, 1, "{}", archived.stdout);
    assert!(archived.stderr.contains("More than one session is named"), "{:?}", archived.stderr);
    assert_eq!(sandbox.sessions().len(), 2, "and nothing moved either");

    // An id says which one, and then the name is theirs alone.
    let named = sandbox.tau(&[], &["rename", &ids[0], "First tidy"], None);
    assert_eq!(named.status, 0, "{}", named.stderr);
    let archived = sandbox.tau(&[], &["archive", "Tidy up"], None);
    assert_eq!(archived.status, 0, "{}", archived.stderr);
    assert_eq!(sandbox.sessions().len(), 1, "the other one is still here: {:?}", sandbox.sessions());
}

/// A prompt handed in with `/later` is kept in the session file: it waits there for a session that
/// is quiet, in this process or a later one.
#[test]
fn a_prompt_handed_in_with_later_waits_in_the_session_file() {
    let sandbox = Sandbox::new();
    // Print mode answers the command and leaves, which is the whole point of handing something in.
    let queued = sandbox.tau(&["not asked in this run"], &["-p", "/later check the flaky test"], None);
    assert_eq!(queued.status, 0, "{}", queued.stderr);
    assert!(queued.stdout.contains("Queued to run when this session is quiet: \"check the flaky test\""), "{}", queued.stdout);
    let sessions = sandbox.sessions();
    assert_eq!(sessions.len(), 1, "the command left a session behind: {sessions:?}");
    let id = sessions[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(sessions[0]["messageCount"].as_u64().unwrap_or(99), 0, "handing a prompt in asks nothing of the model");

    // A second process, opening the same file: the queue came with it, and nothing has run.
    let listed = sandbox.tau(&["nobody asked"], &["-r", &id, "-p", "/later"], None);
    assert_eq!(listed.status, 0, "{}", listed.stderr);
    assert!(listed.stdout.contains("Waiting to run when this session is quiet (1)"), "{}", listed.stdout);
    assert!(listed.stdout.contains("check the flaky test"), "{}", listed.stdout);

    // `/later run` is the person saying now.
    let started = sandbox.tau(&["the queued answer"], &["-r", &id, "-p", "/later run"], None);
    assert_eq!(started.status, 0, "{}", started.stderr);
    assert!(started.stdout.contains("Starting what you queued"), "{}", started.stdout);
    let emptied = sandbox.tau(&["nobody asked"], &["-r", &id, "-p", "/later"], None);
    assert!(emptied.stdout.contains("Nothing is queued to run later"), "{}", emptied.stdout);

    // And `/session` says what is owed, so the count is visible without asking for it.
    let with_two = sandbox.tau(&["nobody asked"], &["-r", &id, "-p", "/later sweep the tests"], None);
    assert_eq!(with_two.status, 0, "{}", with_two.stderr);
    let status = sandbox.tau(&["nobody asked"], &["-r", &id, "-p", "/session"], None);
    assert!(status.stdout.contains("Queued to run when this session is quiet: 1 prompt"), "{}", status.stdout);
}

/// A run that outlives `--timeout` stops the way a stopped run stops, and says it was the clock.
#[test]
fn a_run_that_outlives_its_timeout_ends_at_124_with_its_work_saved() {
    let sandbox = Sandbox::new();
    // A turn that streams nothing and waits: nothing but a deadline ends this run.
    let hung = sandbox.tau_scripted(r#"[{"hang": true}]"#, &["-p", "think about it forever", "--timeout", "1"]);
    assert_eq!(hung.status, 124, "stdout:{}\nstderr:{}", hung.stdout, hung.stderr);
    assert!(hung.stderr.contains("reached its limit of 1 second"), "{}", hung.stderr);
    assert!(hung.stderr.contains("saved"), "and it says the work was kept: {}", hung.stderr);
    // The session holds what was asked, which is the difference between stopping and killing.
    let sessions = sandbox.sessions();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    let found = sandbox.tau(&[], &["sessions", "--query", "think about it forever"], None);
    assert!(found.stdout.contains("think about it forever"), "{}", found.stdout);

    // A run that finishes well inside its limit is the run it always was.
    let quick = sandbox.tau_scripted(r#"[{"text": "short and done"}]"#, &["-p", "say something brief", "--timeout", "60"]);
    assert_eq!(quick.status, 0, "{}", quick.stderr);
    assert!(quick.stdout.contains("short and done"), "{}", quick.stdout);
    assert!(!quick.stderr.contains("limit"), "no mention of a deadline it never neared: {}", quick.stderr);

    // 0 is not a limit of anything, and RPC mode has no run of its own to bound.
    let zero = sandbox.tau(&[], &["-p", "hi", "--timeout", "0"], None);
    assert_eq!(zero.status, 2, "{}", zero.stdout);
    assert!(zero.stderr.contains("invalid value '0'"), "{}", zero.stderr);
    let rpc = sandbox.tau(&[], &["--mode", "rpc", "--timeout", "5"], None);
    assert_eq!(rpc.status, 1, "{}", rpc.stdout);
    assert!(rpc.stderr.contains("RPC mode keeps the session open"), "{}", rpc.stderr);
}

/// `--output` sends the answer to a file, and leaves a file that is already there alone.
#[test]
fn an_answer_can_be_written_to_a_file_instead_of_printed() {
    let sandbox = Sandbox::new();
    let destination = sandbox.project().join("answer.md");
    let path = destination.to_str().unwrap();
    let run = sandbox.tau(&["the written answer"], &["-p", "write me something", "-o", path], None);
    assert_eq!(run.status, 0, "stdout:{}\nstderr:{}", run.stdout, run.stderr);
    assert!(run.stdout.is_empty(), "the file is the standard output now: {:?}", run.stdout);
    assert!(run.stderr.contains("wrote the answer to"), "{}", run.stderr);
    assert_eq!(std::fs::read_to_string(&destination).unwrap(), "the written answer\n");

    // A file that is already there stays there, and the run does not happen at all: an afternoon of
    // notes is not something to discover a command replaced.
    let kept = sandbox.tau(&["nobody sees this"], &["-p", "again", "-o", path], None);
    assert_eq!(kept.status, 1, "{}", kept.stdout);
    assert!(kept.stderr.contains("already exists") && kept.stderr.contains("--force"), "{}", kept.stderr);
    assert_eq!(std::fs::read_to_string(&destination).unwrap(), "the written answer\n", "nothing was replaced");
    assert_eq!(sandbox.sessions().len(), 1, "and the refused run never opened a session");

    // `--force` is what a person says when replacing is the plan.
    let replaced = sandbox.tau(&["the second answer"], &["-p", "again", "-o", path, "--force"], None);
    assert_eq!(replaced.status, 0, "{}", replaced.stderr);
    assert_eq!(std::fs::read_to_string(&destination).unwrap(), "the second answer\n");

    // A directory that is not there is answered before the model is asked for anything.
    let missing = sandbox.tau(&["nothing"], &["-p", "again", "-o", sandbox.project().join("nope/answer.md").to_str().unwrap()], None);
    assert_eq!(missing.status, 1, "{}", missing.stdout);
    assert!(missing.stderr.contains("no directory"), "{}", missing.stderr);
    assert_eq!(sandbox.sessions().len(), 2, "the refused run cost no turn: {:?}", sandbox.sessions());

    // An event stream goes to the file too, because that is what the flag says.
    let events = sandbox.project().join("events.jsonl");
    let streamed = sandbox.tau(&["answered"], &["--mode", "json", "-p", "once", "-o", events.to_str().unwrap()], None);
    assert_eq!(streamed.status, 0, "{}", streamed.stderr);
    assert!(streamed.stdout.is_empty());
    let written = std::fs::read_to_string(&events).unwrap();
    assert!(written.contains("agent_start"), "the events are in the file:\n{written}");

    // RPC mode has no one answer to write, and says so rather than ignoring the flag.
    let refused = sandbox.tau(&[], &["--mode", "rpc", "-o", path], None);
    assert_eq!(refused.status, 1, "{}", refused.stdout);
    assert!(refused.stderr.contains("streams events for its client"), "{}", refused.stderr);
}

/// `tau doctor` reads the session files rather than counting them, so damage that no listing
/// shows is still said.
#[test]
fn doctor_reports_the_session_files_the_listing_has_given_up_on() {
    let sandbox = Sandbox::new();
    let made = sandbox.tau(&["an answer"], &["-p", "one task"], None);
    assert_eq!(made.status, 0, "{}", made.stderr);
    let directory = PathBuf::from(sandbox.sessions()[0]["path"].as_str().unwrap()).parent().unwrap().to_path_buf();

    // A clean folder says nothing about damage, because there is nothing to say.
    let clean = sandbox.tau(&[], &["doctor"], None);
    assert_eq!(clean.status, 1, "no provider has credentials, which is its own problem:\n{}", clean.stdout);
    assert!(!clean.stdout.contains("Sessions to look at"), "a healthy folder is not reported as damage:\n{}", clean.stdout);

    // A file that holds nothing is in the folder and in no list: the conversation has vanished from
    // every picker, and only a read of the directory finds it.
    std::fs::write(directory.join("blank.jsonl"), "").unwrap();
    let damaged = sandbox.tau(&[], &["doctor"], None);
    assert!(damaged.stdout.contains("Sessions to look at: 1 of them hold no entries: blank"), "{}", damaged.stdout);
    assert_eq!(sandbox.sessions().len(), 1, "and the listing still does not show it: {:?}", sandbox.sessions());

    // A few lines the reader skips are said, and are not a problem: a session of the Python version
    // has entries this version does not read, by design.
    std::fs::remove_file(directory.join("blank.jsonl")).unwrap();
    let listed = sandbox.sessions();
    let path = listed[0]["path"].as_str().unwrap();
    std::fs::OpenOptions::new().append(true).open(path).unwrap().write_all(b"{not json\n").unwrap();
    let torn = sandbox.tau(&[], &["doctor"], None);
    assert!(torn.stdout.contains("1 line(s) across 1 file(s) are not entries this Tau reads"), "{}", torn.stdout);
    assert!(!torn.stdout.contains("Sessions to look at"), "skipping a line is not damage:\n{}", torn.stdout);
}

/// `--no-auto-compact` is a decision about this run, and the session says so rather than
/// remembering it only as a number far away.
#[test]
fn a_run_can_refuse_to_be_summarized() {
    let sandbox = Sandbox::new();
    let asked = sandbox.tau(&["an answer"], &["-p", "/session"], None);
    assert_eq!(asked.status, 0, "{}", asked.stderr);
    assert!(asked.stdout.contains("Automatic compaction: above"), "on by default:\n{}", asked.stdout);

    let refused = sandbox.tau(&["an answer"], &["-p", "/session", "--no-auto-compact"], None);
    assert_eq!(refused.status, 0, "{}", refused.stderr);
    assert!(refused.stdout.contains("Automatic compaction: off"), "{}", refused.stdout);
    // `/compact` is still there: refusing to be summarized automatically is not refusing to be
    // summarized, and the person is the one who decides what leaves the context. A session this
    // small has nothing to take away, and says so rather than that compaction is off.
    let manual = sandbox.tau(&["an answer"], &["-p", "/compact", "--no-auto-compact"], None);
    assert_eq!(manual.status, 0, "{}", manual.stderr);
    assert!(manual.stdout.contains("compact") && !manual.stdout.contains("off"), "manual compaction still answers: {}", manual.stdout);

    // A switch and a threshold say different things about the same pressure.
    let both = sandbox.tau(&[], &["-p", "hi", "--no-auto-compact", "--auto-compact-threshold", "1000"], None);
    assert_eq!(both.status, 2, "{}", both.stdout);
    assert!(both.stderr.contains("cannot be used with"), "{}", both.stderr);

    // The configuration's own `auto_compact = false` still means the same thing, so the flag is
    // added to it rather than replacing the rule.
    std::fs::create_dir_all(sandbox.tau_home()).unwrap();
    std::fs::write(sandbox.tau_home().join("config.toml"), "auto_compact = false\n").unwrap();
    let configured = sandbox.tau(&["an answer"], &["-p", "/session"], None);
    assert!(configured.stdout.contains("Automatic compaction: off"), "{}", configured.stdout);
}

#[test]
fn a_session_is_found_by_what_was_said_in_it() {
    let sandbox = Sandbox::new();
    sandbox.tau(&["the limiter watches the rate closely"], &["-p", "fix the rate limiter please"], None);
    sandbox.tau(&["not the same subject"], &["-p", "what is the weather like"], None);

    let found = sandbox.tau(&[], &["sessions", "--query", "rate limiter"], None);
    assert_eq!(found.status, 0, "{}", found.stderr);
    assert!(found.stdout.contains("fix the rate limiter please"), "the row of the session that says it:\n{}", found.stdout);
    assert!(!found.stdout.contains("what is the weather"), "the other session is not in the list");
    assert!(found.stdout.contains("user: fix the rate limiter please"), "the row says where the words were found:\n{}", found.stdout);

    // Words from two different things said are not one answer, even when both were said.
    let split = sandbox.tau(&[], &["sessions", "--query", "limiter weather"], None);
    assert!(split.stdout.contains("No session of this directory says \"limiter weather\""), "{}", split.stdout);

    // What the model said counts as what was said; the second session answers a different question.
    let by_model = sandbox.tau(&[], &["sessions", "--query", "watches the rate"], None);
    assert!(by_model.stdout.contains("assistant: the limiter watches the rate closely"), "{}", by_model.stdout);

    // JSON carries the entry each match was found in, so a caller can open the session there.
    let listed = sandbox.tau(&[], &["sessions", "--query", "rate limiter", "--json"], None);
    let hits: Vec<Value> = serde_json::from_str(&listed.stdout).unwrap();
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0]["firstMessage"], "fix the rate limiter please", "the session that says it is the one listed");
    assert_eq!(hits[0]["snippets"][0]["foundIn"], "user");
    assert!(hits[0]["snippets"][0]["entryId"].is_string(), "{:?}", hits[0]["snippets"]);

    // Listing without a query is unchanged: no snippets, every session, the same fields.
    let plain = sandbox.tau(&[], &["sessions", "--json"], None);
    let all: Vec<Value> = serde_json::from_str(&plain.stdout).unwrap();
    assert_eq!(all.len(), 2);
    assert!(all.iter().all(|session| session["snippets"].as_array().is_some_and(Vec::is_empty)), "a listing makes no claims about matches");
    for key in ["id", "path", "messageCount", "createdAt", "updatedAt"] {
        assert!(all[0].get(key).is_some(), "a search result is a session row first, so it keeps {key}");
    }
}

/// What a model costs when the person says so. Two answers of 1.25k prompt and 100 output
/// tokens, at `input = 3, output = 15` per million, are 0.009 dollars.
#[test]
fn usage_prices_the_answers_with_the_catalog_the_command_reads() {
    let sandbox = Sandbox::new();
    std::fs::create_dir_all(sandbox.tau_home()).unwrap();
    std::fs::write(
        sandbox.tau_home().join("config.toml"),
        r#"
[[providers]]
name = "fake"
kind = "openai-compatible"
base_url = "http://localhost:1"
models = ["fake-model"]

[providers.model_metadata.fake-model]
cost = { input = 3, output = 15 }
"#,
    )
    .unwrap();
    let turn = serde_json::json!({"text": "done", "usage": {"input": 1_000, "output": 100, "cacheRead": 250}});
    let script = format!("[{turn}]");
    for prompt in ["one", "two"] {
        let run = sandbox.tau_scripted(&script, &["-p", prompt]);
        assert_eq!(run.status, 0, "{}", run.stderr);
    }
    let table = sandbox.tau(&[], &["usage"], None);
    assert_eq!(table.status, 0, "{}", table.stderr);
    let row = table.stdout.lines().find(|line| line.starts_with("fake/fake-model")).unwrap_or_else(|| panic!("no row for the model:\n{}", table.stdout));
    assert!(row.contains("$0.0090"), "two answers at the prices written down: {row}");
    assert!(!table.stdout.contains("no price in the catalog"), "nothing was left unpriced:\n{}", table.stdout);
}

/// What a model costs when nobody says so, and what the addition covers.
#[test]
fn usage_adds_up_the_answers_a_project_has_paid_for() {
    let sandbox = Sandbox::new();
    let turn = serde_json::json!({"text": "done", "usage": {"input": 1_000, "output": 100, "cacheRead": 250}});
    let script = format!("[{turn}]");
    for prompt in ["one task", "two task"] {
        let run = sandbox.tau_scripted(&script, &["-p", prompt]);
        assert_eq!(run.status, 0, "{}", run.stderr);
    }

    let table = sandbox.tau(&[], &["usage"], None);
    assert_eq!(table.status, 0, "{}", table.stderr);
    let row = table.stdout.lines().find(|line| line.starts_with("fake/fake-model")).unwrap_or_else(|| panic!("no row for the model:\n{}", table.stdout));
    // Prompt tokens are fresh input plus what the cache served, so 1.25k an answer.
    assert!(row.contains("2") && row.contains("2.5k") && row.contains("200"), "one row, both answers: {row}");
    assert!(row.contains("20%"), "a fifth of the prompt was a cache read: {row}");
    assert!(row.contains("unknown"), "this model is on nobody's price list: {row}");
    assert!(table.stdout.contains("no price in the catalog"), "and the table says why:\n{}", table.stdout);

    // The same answer as data, for a script.
    let json = sandbox.tau(&[], &["usage", "--json"], None);
    let report: Value = serde_json::from_str(&json.stdout).unwrap();
    assert_eq!(report["groupBy"], "model");
    assert_eq!(report["total"]["responses"], 2);
    assert_eq!(report["total"]["inputTokens"], 2_500);
    assert_eq!(report["total"]["cachedInputTokens"], 500);
    assert_eq!(report["total"]["estimatedCost"], Value::Null, "an unknown price is null, not 0");
    assert_eq!(report["total"]["unpriced"], true);

    // Grouped by day, both answers are from today, and a scope of one day keeps them.
    let daily = sandbox.tau(&[], &["usage", "--by", "day", "--days", "1", "--json"], None);
    let report: Value = serde_json::from_str(&daily.stdout).unwrap();
    let rows = report["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "one day, one row: {rows:?}");
    assert_eq!(rows[0]["responses"], 2);

    // `--days` counts whole days, and 0 is a day of nothing.
    let none = sandbox.tau(&[], &["usage", "--days", "0"], None);
    assert_eq!(none.status, 1, "{}", none.stdout);
    assert!(none.stderr.contains("at least 1"), "{}", none.stderr);

    // An archived session is out of the ordinary scope and in the archived one, which is the same
    // rule `tau sessions` has: the figures follow the list, not the other way round.
    let ids = sandbox.sessions();
    let archived = sandbox.tau(&[], &["archive", ids[0]["id"].as_str().unwrap()], None);
    assert_eq!(archived.status, 0, "{}", archived.stderr);
    let kept: Value = serde_json::from_str(&sandbox.tau(&[], &["usage", "--json"], None).stdout).unwrap();
    assert_eq!(kept["total"]["responses"], 1, "the archived answer is not in this scope");
    let hidden: Value = serde_json::from_str(&sandbox.tau(&[], &["usage", "--archived", "--json"], None).stdout).unwrap();
    assert_eq!(hidden["total"]["responses"], 1, "and it is in the archived one");
}

/// Move a session file's last change into the past, so a rule about age has something old to
/// bite on. The standard library cannot set a modification time, so this asks the machine, and
/// asks it for a fixed date rather than a relative one: nothing about the test's clock should
/// matter as long as it is after 2020 and before 2100.
fn backdate(path: &Path) {
    #[cfg(unix)]
    let (program, arguments): (&str, Vec<String>) = ("touch", vec!["-t".to_owned(), "202001010000.00".to_owned(), path.to_string_lossy().into_owned()]);
    #[cfg(windows)]
    let (program, arguments): (&str, Vec<String>) =
        ("powershell", vec!["-NoProfile".to_owned(), "-Command".to_owned(), format!("(Get-Item '{}').LastWriteTime = Get-Date '2020-01-01'", path.display())]);
    let done = Command::new(program).args(&arguments).output().unwrap();
    assert!(done.status.success(), "could not move {} into the past: {}", path.display(), String::from_utf8_lossy(&done.stderr));
}

/// The line a delete shows is read once, by whoever is deciding. Counting the same thing twice is the
/// kind of thing a plural that is already in the template does.
#[test]
fn the_deleted_session_is_described_once() {
    let sandbox = Sandbox::new();
    let made = sandbox.tau(&["an answer"], &["-p", "say something first"], None);
    assert_eq!(made.status, 0, "{}{} ", made.stdout, made.stderr);
    let listed = sandbox.sessions();
    let id = listed[0]["id"].as_str().unwrap().to_owned();

    let gone = sandbox.tau(&[], &["delete", "--yes", &id], None);
    let said = format!("{}{}", gone.stdout, gone.stderr);
    assert!(said.contains("2 messages, this directory"), "{said}");
    assert!(!said.contains("messages messages") && !said.contains("message messages"), "the count is said once: {said}");
    assert!(!said.contains("1 message, this directory") || !said.contains("1 messages"), "and it agrees with its own number: {said}");
}

/// A queued prompt is the one thing in a session file that was never asked. A delete that counts only
/// bytes throws a question away without mentioning it, so both the group listing and the removal say
/// how much was waiting.
#[test]
fn a_delete_names_the_prompts_still_queued_in_the_session_it_removes() {
    let sandbox = Sandbox::new();
    let made = sandbox.tau(&[], &["-p", "/later check the flaky test"], None);
    assert_eq!(made.status, 0, "{}{} ", made.stdout, made.stderr);
    let listed = sandbox.sessions();
    assert_eq!(listed.len(), 1, "the queue is kept in the session file: {}", serde_json::to_string(&listed).unwrap());
    let id = listed[0]["id"].as_str().unwrap().to_owned();
    let path = PathBuf::from(listed[0]["path"].as_str().unwrap());

    // The dry run of a group, which is the moment the question is worth asking.
    backdate(&path);
    let preview = sandbox.tau(&[], &["delete", "--older-than", "30"], None);
    let shown = format!("{}{}", preview.stdout, preview.stderr);
    assert!(preview.stdout.contains("queued") || preview.stderr.contains("queued"), "{shown}");

    // And the delete after, because `--yes` never asked and there is no second chance.
    let gone = sandbox.tau(&[], &["delete", "--yes", &id], None);
    let said = format!("{}{}", gone.stdout, gone.stderr);
    assert_eq!(gone.status, 0, "{said}");
    assert!(said.contains("1 prompt queued with /later was never run, and went with the file."), "{said}");
    assert!(!path.exists(), "the session is gone: {said}");
}

/// The whole point of the flag: the old ones are listed, and only go when `--yes` says so.
#[test]
fn an_old_group_of_sessions_is_listed_and_then_deleted() {
    let sandbox = Sandbox::new();
    for prompt in ["keep me", "drop me", "drop me too"] {
        let made = sandbox.tau(&["an answer"], &["-p", prompt], None);
        assert_eq!(made.status, 0, "{}", made.stderr);
    }
    let listed = sandbox.sessions();
    assert_eq!(listed.len(), 3);
    let directory = PathBuf::from(listed[0]["path"].as_str().unwrap()).parent().unwrap().to_path_buf();
    for session in listed.iter().filter(|session| session["firstMessage"].as_str().unwrap().starts_with("drop")) {
        backdate(Path::new(session["path"].as_str().unwrap()));
    }

    // A session the Python version wrote sits in the same folder and must not be removed by this
    // one, which keeps its own index of the directory. It is old, it is in the group, and the
    // group still finishes: it is refused by name while the others go.
    std::fs::write(directory.join("py-old.jsonl"), include_str!("../../tau-agent/tests/fixtures/python_tau_compaction.jsonl")).unwrap();
    std::fs::write(
        directory.join("index.jsonl"),
        "{\"id\":\"py-old\",\"path\":\"py-old.jsonl\",\"cwd\":\"/w\",\"model\":\"m\",\"created_at\":1.0,\"updated_at\":2.0}\n",
    )
    .unwrap();
    backdate(&directory.join("py-old.jsonl"));

    let dry = sandbox.tau(&[], &["delete", "--older-than", "30"], None);
    assert_eq!(dry.status, 0, "{}", dry.stderr);
    assert!(dry.stdout.contains("drop me") && dry.stdout.contains("py-old"), "the old ones are shown:\n{}", dry.stdout);
    assert!(!dry.stdout.contains("keep me"), "the young one is not:\n{}", dry.stdout);
    assert!(dry.stdout.contains("Nothing was deleted. Add --yes"), "{}", dry.stdout);
    assert_eq!(sandbox.sessions().len(), 4, "the dry run touched nothing");

    let gone = sandbox.tau(&[], &["delete", "--older-than", "30", "--yes"], None);
    assert_eq!(gone.status, 0, "{}", gone.stderr);
    assert!(gone.stdout.contains("Deleted 2 session(s)"), "{}", gone.stdout);
    assert!(gone.stdout.contains("freed"), "and it says what that cost to store:\n{}", gone.stdout);
    assert!(gone.stdout.contains("Left alone: py-old"), "the one it must not touch is named, and is not a failure:\n{}", gone.stdout);
    assert!(exists(&directory.join("py-old.jsonl")), "refused means left alone");
    let kept = sandbox.sessions();
    assert_eq!(kept.len(), 2, "the session from now, and the Python one: {kept:?}");
    assert!(kept.iter().any(|session| session["firstMessage"] == "keep me"));
    // Its lock file went with it, which is the part an orphaned `.lock` would leave behind.
    let dropped = listed.iter().find(|session| session["firstMessage"] == "drop me").unwrap();
    let dropped_path = PathBuf::from(dropped["path"].as_str().unwrap());
    assert!(!exists(&dropped_path));
    assert!(!exists(&directory.join(format!(".{}.lock", dropped_path.file_name().unwrap().to_str().unwrap()))));
}

/// `--older-than` on both commands, and the guards around a delete that names no session.
#[test]
fn a_group_of_sessions_is_listed_before_it_is_deleted() {
    let sandbox = Sandbox::new();
    let made = sandbox.tau(&["first"], &["-p", "one task"], None);
    assert_eq!(made.status, 0, "{}", made.stderr);

    // Nothing named and no days given: the command refuses to guess what to remove.
    let none = sandbox.tau(&[], &["delete"], None);
    assert_eq!(none.status, 1, "{}", none.stdout);
    assert!(none.stderr.contains("Name a session"), "{}", none.stderr);

    // A day count below 1 is refused by both commands that take one, because 0 would mean
    // "everything" to a rule that was probably meant to mean "nearly everything".
    for command in ["delete", "sessions"] {
        let zero = sandbox.tau(&[], &[command, "--older-than", "0"], None);
        assert_eq!(zero.status, 1, "{command} accepted 0 days");
        assert!(zero.stderr.contains("at least 1"), "{command}: {}", zero.stderr);
    }

    // Naming one session and asking for a group are refused together.
    let both = sandbox.tau(&[], &["delete", "abcd", "--older-than", "30"], None);
    assert_eq!(both.status, 1, "{}", both.stdout);
    assert!(both.stderr.contains("name one session or none"), "{}", both.stderr);

    // A session from a moment ago is younger than any of these rules, so both commands say so
    // without touching it -- and say it as "nothing this old", not as "no sessions".
    let dry = sandbox.tau(&[], &["delete", "--older-than", "30"], None);
    assert_eq!(dry.status, 0, "{}", dry.stderr);
    assert!(dry.stdout.contains("No session of this directory was last changed more than 30 days ago"), "{}", dry.stdout);
    let listed = sandbox.tau(&[], &["sessions", "--older-than", "1"], None);
    assert!(listed.stdout.contains("No session of this directory was last changed more than 1 day ago"), "{}", listed.stdout);
    let as_json = sandbox.tau(&[], &["sessions", "--older-than", "30", "--json"], None);
    assert_eq!(serde_json::from_str::<Vec<Value>>(&as_json.stdout).unwrap().len(), 0);
    assert_eq!(sandbox.sessions().len(), 1, "nothing was deleted on the way");
}

#[test]
fn a_session_is_deleted_only_when_the_command_says_so() {
    let sandbox = Sandbox::new();
    for prompt in ["first job", "second job"] {
        sandbox.tau(&["done"], &["-p", prompt], None);
    }
    let ids = || sandbox.sessions().iter().map(|session| session["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
    let before = ids();
    assert_eq!(before.len(), 2);

    // Without `--yes` and with nothing to ask, it refuses and touches nothing. A prompt that
    // reads an empty line as consent would delete conversations nobody agreed to lose.
    let refused = sandbox.tau(&[], &["delete", &before[0]], None);
    assert_eq!(refused.status, 1, "{}", refused.stdout);
    assert!(refused.stderr.contains("cannot be undone") || refused.stdout.contains("cannot be undone"), "{}{} ", refused.stderr, refused.stdout);
    assert!(refused.stderr.contains("--yes") || refused.stdout.contains("--yes"), "the answer says how to mean it");
    assert_eq!(ids(), before, "a refusal deleted something");

    // Saying so deletes one, and only that one.
    let deleted = sandbox.tau(&[], &["delete", &before[1], "--yes"], None);
    assert_eq!(deleted.status, 0, "{}", deleted.stderr);
    assert!(deleted.stdout.contains("Deleted") && deleted.stdout.contains("Freed"), "{}", deleted.stdout);
    assert_eq!(ids(), [before[0].clone()]);

    // Its lock file went with it, and no other file in the folder was touched.
    let files = |folder: &Path| std::fs::read_dir(folder).unwrap().flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>();
    let home = sandbox.root.path().join("user/.tau/sessions");
    let project = files(&home).into_iter().map(|name| home.join(name)).find(|folder| folder.is_dir()).expect("the project folder");
    let left = files(&project);
    assert_eq!(left.iter().filter(|name| name.ends_with(".jsonl")).count(), 1, "{left:?}");
    assert!(left.iter().any(|name| name.ends_with(".lock")), "the kept session lost its lock file: {left:?}");
    assert!(!left.iter().any(|name| name.contains(&before[1])), "a file of the deleted session is left: {left:?}");

    // An answer of "no" at a real prompt deletes nothing; an unknown id is an error, not a no-op.
    let unknown = sandbox.tau(&[], &["delete", "00000000", "--yes"], None);
    assert_eq!(unknown.status, 1);
    assert!(unknown.stderr.contains("begins with") || unknown.stderr.contains("No session"), "{}", unknown.stderr);
}

#[test]
fn a_session_of_the_other_version_survives_a_delete_attempt() {
    let sandbox = Sandbox::new();
    // Make this project's folder the way the program makes it, rather than guessing the name it
    // hashes a directory into: the point of the test is what happens to a session *of this
    // project*, and a folder named by hand would have tested the other-directory rule instead.
    sandbox.tau(&["an answer"], &["-p", "one session of mine"], None);
    let project = PathBuf::from(sandbox.sessions()[0]["path"].as_str().unwrap()).parent().unwrap().to_path_buf();
    let fixture = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../tau-agent/tests/fixtures/python_tau_compaction.jsonl")).unwrap();
    std::fs::write(project.join("py-9.jsonl"), fixture).unwrap();
    std::fs::write(
        project.join("index.jsonl"),
        "{\"id\":\"py-9\",\"path\":\"py-9.jsonl\",\"cwd\":\"/w\",\"model\":\"m\",\"created_at\":1.0,\"updated_at\":2.0}\n",
    )
    .unwrap();
    assert!(sandbox.sessions().iter().any(|session| session["id"] == "py-9"), "the session of the other version is not even listed");

    let run = sandbox.tau(&[], &["delete", "py-9", "--yes"], None);
    assert_eq!(run.status, 1, "{}", run.stdout);
    assert!(run.stderr.contains("Python version"), "{}", run.stderr);
    assert!(run.stderr.contains("index"), "the refusal should say why: {}", run.stderr);
    assert!(project.join("py-9.jsonl").exists(), "the refusal removed a session of the other version");
    assert!(project.join("index.jsonl").exists(), "the index was taken too");
    // The person's own session is still there, and still deletable.
    let mine = sandbox.sessions().into_iter().find(|session| session["id"] != "py-9").unwrap();
    let id = mine["id"].as_str().unwrap().to_owned();
    assert_eq!(sandbox.tau(&[], &["delete", &id, "--yes"], None).status, 0);
    assert!(sandbox.sessions().iter().any(|session| session["id"] == "py-9"), "deleting one session took another with it");
}

#[test]
fn a_session_named_by_its_path_is_deleted_as_the_session_it_is() {
    let sandbox = Sandbox::new();
    sandbox.tau(&["an answer"], &["-p", "the prompt to find later"], None);
    let session = &sandbox.sessions()[0];
    let file = PathBuf::from(session["path"].as_str().unwrap());
    assert!(file.is_file());

    let run = sandbox.tau(&[], &["delete", &file.display().to_string(), "--yes"], None);
    assert_eq!(run.status, 0, "{}", run.stderr);
    assert!(run.stdout.contains("Deleted"), "{}", run.stdout);
    assert!(!file.exists());
    assert!(sandbox.sessions().is_empty());
}

#[test]
fn an_archived_session_is_deleted_without_being_brought_back_first() {
    let sandbox = Sandbox::new();
    sandbox.tau(&["done"], &["-p", "a finished job"], None);
    let id = sandbox.sessions()[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(sandbox.tau(&[], &["archive", &id], None).status, 0);

    // The ordinary answer is "bring it back first", which for a delete would be a joke.
    let plain = sandbox.tau(&[], &["delete", &id, "--yes"], None);
    let with_flag = sandbox.tau(&[], &["delete", &id, "--yes", "--archived"], None);
    assert_eq!(with_flag.status, 0, "{} / {}", plain.stderr, with_flag.stderr);
    assert!(with_flag.stdout.contains("archived"), "{}", with_flag.stdout);
    assert!(sandbox.sessions().is_empty());
}

#[test]
fn print_mode_answers_once_and_the_session_is_on_disk() {
    let sandbox = Sandbox::new();
    let run = sandbox.tau(&["hello from the model"], &["-p", "say hello"], None);
    assert_eq!((run.status, run.stdout.as_str()), (0, "hello from the model\n"), "{}", run.stderr);

    let sessions = sandbox.sessions();
    assert_eq!(sessions.len(), 1);
    assert_eq!((sessions[0]["firstMessage"].as_str(), sessions[0]["messageCount"].as_u64()), (Some("say hello"), Some(2)));
    let table = sandbox.tau(&[], &["sessions"], None);
    let row = table.stdout.lines().next().unwrap();
    assert!(row.contains("2 msgs") && row.contains("fake-model") && row.ends_with("say hello"), "{row}");

    // -c goes on with it; the second request carries the first exchange.
    let again = sandbox.tau(&["and again"], &["-c", "-p", "once more"], None);
    assert_eq!(again.stdout, "and again\n");
    assert_eq!(sandbox.sessions()[0]["messageCount"], 4);
}

#[test]
fn json_mode_is_one_event_a_line_and_names_the_session_first() {
    let sandbox = Sandbox::new();
    let run = sandbox.tau(&["hi"], &["--mode", "json", "hello"], None);
    assert_eq!(run.status, 0, "{}", run.stderr);
    let events: Vec<Value> = run.stdout.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(events[0]["type"], "session_start");
    assert_eq!(events[0]["sessionId"], sandbox.sessions()[0]["id"]);
    assert_eq!(events.last().unwrap()["type"], "agent_settled");
    assert_eq!(user_messages(&run), ["hello"]);

    // A flag may come after the prompt, and a prompt that begins with a dash goes after `--`.
    let after = sandbox.tau(&["hi"], &["hello", "there", "--mode", "json"], None);
    assert_eq!(user_messages(&after), ["hello there"], "{}", after.stderr);
    let dashed = sandbox.tau(&["hi"], &["--mode", "json", "--", "-1", "is", "a", "number"], None);
    assert_eq!(user_messages(&dashed), ["-1 is a number"], "{}", dashed.stderr);
}

#[test]
fn transcript_mode_writes_the_answer_to_one_stream_and_what_the_tools_did_to_the_other() {
    let sandbox = Sandbox::new();
    let mut command = sandbox.command(&[], &["--mode", "transcript", "say it"]);
    let script = r#"[{"toolCalls": [{"name": "bash", "arguments": {"command": "echo from-the-tool", "description": "Echoing"}}]}, {"text": "All done."}]"#;
    std::fs::write(sandbox.root.path().join("script.json"), script).unwrap();
    let output = command.stdin(Stdio::null()).output().unwrap();
    let (answer, rest) = (String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "{rest}");
    assert_eq!(answer.trim(), "All done.", "standard output is the answer and nothing else");
    assert!(rest.contains("echo from-the-tool") && rest.matches("from-the-tool").count() >= 2, "the call and its output: {rest}");

    // In text mode the same run prints the answer only, on both streams.
    let mut command = sandbox.command(&[], &["-p", "say it"]);
    std::fs::write(sandbox.root.path().join("script.json"), script).unwrap();
    let output = command.stdin(Stdio::null()).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout), "All done.\n");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("from-the-tool"));
}

#[test]
fn what_is_piped_in_comes_first_and_is_text_for_the_model_whatever_it_begins_with() {
    let sandbox = Sandbox::new();
    let piped = "!touch should-not-exist\n/quit\nthe rest of a file\n";
    let run = sandbox.tau(&["read"], &["--mode", "json", "summarize this"], Some(piped));
    assert_eq!(run.status, 0, "{}", run.stderr);
    assert_eq!(user_messages(&run), ["!touch should-not-exist\n/quit\nthe rest of a file\n\nsummarize this"]);

    // With nothing else, what is piped in is the prompt, and still not a command.
    let alone = sandbox.tau(&["read"], &["--mode", "json"], Some("!touch should-not-exist"));
    assert_eq!(user_messages(&alone), ["!touch should-not-exist"]);
    assert!(!exists(&sandbox.project().join("should-not-exist")), "nothing that was piped in ran as a shell command");
}

#[test]
fn a_command_is_what_the_user_typed_as_the_prompt() {
    let sandbox = Sandbox::new();
    let shell = sandbox.tau(&[], &["-p", "!echo from-the-shell"], None);
    assert_eq!(shell.status, 0, "{}", shell.stderr);
    assert!(shell.stdout.starts_with("$ echo from-the-shell\n") && shell.stdout.ends_with("from-the-shell\n"), "{}", shell.stdout);

    let status = sandbox.tau(&[], &["-p", "/session"], None);
    assert!(status.stdout.contains("Model: fake/fake-model"), "{}", status.stdout);

    // A command and piped input together are refused: it is not clear what was meant, and
    // running a command on text from a pipe is what must not happen.
    for command in ["!cat", "/session"] {
        let refused = sandbox.tau(&["never"], &["-p", command], Some("some text"));
        assert_eq!(refused.status, 1);
        assert!(refused.stderr.contains("piped input cannot go with a command"), "{}", refused.stderr);
        assert_eq!(refused.stdout, "");
    }
}

#[test]
fn a_bare_name_is_a_session_id_even_when_a_file_has_that_name() {
    let sandbox = Sandbox::new();
    let notes = sandbox.project().join("notes");
    std::fs::write(&notes, "remember the milk\n").unwrap();
    assert_eq!(sandbox.tau(&["one"], &["--session-id", "notes", "-p", "first"], None).status, 0);
    let resumed = sandbox.tau(&["two"], &["-r", "notes", "-p", "second"], None);
    assert_eq!((resumed.status, resumed.stdout.as_str()), (0, "two\n"), "{}", resumed.stderr);
    assert_eq!(std::fs::read_to_string(&notes).unwrap(), "remember the milk\n", "the file of that name was not touched");
    let sessions = sandbox.sessions();
    assert_eq!((sessions.len(), sessions[0]["id"].as_str(), sessions[0]["messageCount"].as_u64()), (1, Some("notes"), Some(4)));

    // A path is a path, and a file that is no session is not opened.
    let not_a_session = sandbox.tau(&["never"], &["-r", "./notes", "-p", "third"], None);
    assert_eq!(not_a_session.status, 1);
    assert!(not_a_session.stderr.contains("is not a session file"), "{}", not_a_session.stderr);
    assert_eq!(std::fs::read_to_string(&notes).unwrap(), "remember the milk\n");
}

#[test]
fn an_exact_id_is_never_taken_for_the_beginning_of_another() {
    let sandbox = Sandbox::new();
    for id in ["job1", "job10"] {
        assert_eq!(sandbox.tau(&["done"], &["--session-id", id, "-p", "work"], None).status, 0);
    }
    let taken = sandbox.tau(&["never"], &["--session-id", "job1", "-p", "work"], None);
    assert!(taken.status == 1 && taken.stderr.contains("A session with the id job1 already exists."), "{}", taken.stderr);

    let archived = sandbox.tau(&[], &["archive", "job1"], None);
    assert_eq!(archived.status, 0, "job1 is a whole id, not an ambiguous beginning: {}", archived.stderr);
    let saved = || sandbox.sessions().iter().map(|session| session["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
    assert_eq!(saved(), ["job10"]);
    // Archiving it once more does not archive the session that begins like it.
    let again = sandbox.tau(&[], &["archive", "job1"], None);
    assert!(again.status == 1 && again.stderr.contains("Session job1 is already archived."), "{}", again.stderr);
    assert_eq!(saved(), ["job10"]);

    // The archived id does not open the session that begins like it.
    let resumed = sandbox.tau(&["never"], &["-r", "job1", "-p", "more"], None);
    assert_eq!(resumed.status, 1);
    assert!(resumed.stderr.contains("Session job1 is archived. Bring it back with `tau unarchive job1`."), "{}", resumed.stderr);
    assert_eq!(sandbox.sessions()[0]["messageCount"], 2, "job10 was not written to");

    assert_eq!(sandbox.tau(&[], &["unarchive", "job1"], None).status, 0);
    assert_eq!(sandbox.tau(&["more"], &["-r", "job1", "-p", "more"], None).stdout, "more\n");

    // The other way round: job10 is archived, and bringing back job1, which is not, does
    // not bring back job10.
    assert_eq!(sandbox.tau(&[], &["archive", "job10"], None).status, 0);
    let back = sandbox.tau(&[], &["unarchive", "job1"], None);
    assert!(back.status == 1 && back.stderr.contains("Session job1 is not archived."), "{}", back.stderr);
    assert_eq!(saved(), ["job1"]);
    // Nothing, or a blank, is not the beginning of every id.
    for blank in ["", " "] {
        for command in ["archive", "unarchive"] {
            let refused = sandbox.tau(&[], &[command, blank], None);
            assert!(refused.status == 1 && refused.stderr.contains("Invalid session id"), "{command} {blank:?}: {}", refused.stderr);
        }
    }
    assert_eq!(saved(), ["job1"]);
    // A beginning that only one archived session has still names it.
    assert_eq!(sandbox.tau(&[], &["unarchive", "job10"], None).status, 0);
    let mut both = saved();
    both.sort();
    assert_eq!(both, ["job1", "job10"]);
}

#[test]
fn sessions_are_exported_by_command_and_by_flag() {
    let sandbox = Sandbox::new();
    sandbox.tau(&["an answer"], &["--session-id", "to-export", "-p", "a question"], None);
    let by_command = sandbox.tau(&[], &["export", "to-export", "out.md"], None);
    assert_eq!(by_command.status, 0, "{}", by_command.stderr);
    let markdown = std::fs::read_to_string(sandbox.project().join("out.md")).unwrap();
    assert!(markdown.contains("a question") && markdown.contains("an answer"));
    let by_flag = sandbox.tau(&[], &["--export", "to-export", "out.html"], None);
    assert_eq!(by_flag.status, 0, "{}", by_flag.stderr);
    assert!(std::fs::read_to_string(sandbox.project().join("out.html")).unwrap().contains("an answer"));
    let html = sandbox.tau(&[], &["export", "to-export", "attached.html", "--include-jsonl"], None);
    assert_eq!(html.status, 0, "{}", html.stderr);
    assert!(html.stderr.contains("attachment that may contain private content"));
    let page = std::fs::read_to_string(sandbox.project().join("attached.html")).unwrap();
    assert!(page.contains("Download JSONL") && page.contains("Current system prompt: no."));
    let slash = sandbox.tau(&[], &["--resume", "to-export", "-p", "/export --include-jsonl slash.html"], None);
    assert_eq!(slash.status, 0, "{}", slash.stderr);
    assert_eq!(slash.stdout.lines().count(), 1, "{}", slash.stdout);
    assert!(slash.stdout.ends_with("slash.html\n"));
    assert!(slash.stderr.contains("attachment that may contain private content"));
    let raw = sandbox.tau(&[], &["export", "to-export", "out.jsonl"], None);
    assert_eq!(raw.status, 0);
    assert!(raw.stderr.contains("Review the JSONL before sharing"));
    let invalid = sandbox.tau(&[], &["export", "to-export", "invalid.md", "--include-jsonl"], None);
    assert_eq!(invalid.status, 1);
    assert!(!sandbox.project().join("invalid.md").exists());
    let both = sandbox.tau(&[], &["export", "to-export", "a.md", "-o", "b.md"], None);
    assert_eq!(both.status, 2, "two destinations are one too many");
}

#[test]
fn what_cannot_work_is_refused_before_anything_runs() {
    let sandbox = Sandbox::new();
    let misspelt = sandbox.tau(&["never"], &["--tools", "raed", "-p", "hi"], None);
    assert_eq!(misspelt.status, 1);
    assert!(misspelt.stderr.contains("There is no tool named raed. The tools are: read, write, edit, bash."), "{}", misspelt.stderr);
    assert_eq!(sandbox.tau(&["fine"], &["--tools", " read , bash ", "-p", "hi"], None).stdout, "fine\n", "spaces around names are not part of them");
    assert_eq!(sandbox.tau(&["never"], &["--tools", " , ", "-p", "hi"], None).status, 1);

    for refused in [&["--max-turns", "0", "-p", "hi"][..], &["--no-session", "--session-id", "x", "-p", "hi"], &["-c", "--session-id", "x", "-p", "hi"]] {
        let run = sandbox.tau(&["never"], refused, None);
        assert_eq!(run.status, 2, "{refused:?}: {}", run.stderr);
    }
    let nothing = sandbox.tau(&["never"], &["-p"], None);
    assert!(nothing.status == 1 && nothing.stderr.contains("there is no prompt"), "{}", nothing.stderr);
    assert_eq!(sandbox.sessions().len(), 1, "only the one run that was allowed left a session");
}

#[test]
fn a_session_can_be_named_from_outside_it() {
    let sandbox = Sandbox::new();
    for id in ["job1", "job10"] {
        assert_eq!(sandbox.tau(&["done"], &["--session-id", id, "-p", "work"], None).status, 0);
    }
    let before = sandbox.sessions();
    let count = |id: &str| before.iter().find(|session| session["id"].as_str() == Some(id)).map(|session| session["messageCount"].as_u64());
    assert_eq!((count("job1"), count("job10")), (Some(Some(2)), Some(Some(2))), "{before:?}");

    // A name of more than one word is the reason the argument takes several: no quoting rules for a
    // command line to get wrong.
    let renamed = sandbox.tau(&[], &["rename", "job1", "Payments", "retry"], None);
    assert_eq!(renamed.status, 0, "{}", renamed.stderr);
    assert!(renamed.stdout.contains("Payments retry"), "{}", renamed.stdout);
    // Asserted per session rather than as one list: the list is ordered newest first, and renaming a
    // session has just made it the newest thing, which is not what this is about.
    let named = sandbox.sessions();
    let listed = |id: &str| named.iter().find(|session| session["id"].as_str() == Some(id)).map(|session| session["name"].as_str().map(str::to_owned));
    assert_eq!((listed("job1"), listed("job10")), (Some(Some("Payments retry".to_owned())), Some(None)), "{named:?}");
    // The conversation is what it was. A rename adds a line and takes nothing away.
    let after = sandbox.sessions();
    let message_count = |id: &str| after.iter().find(|session| session["id"].as_str() == Some(id)).map(|session| session["messageCount"].as_u64());
    assert_eq!(message_count("job1"), Some(Some(2)), "a rename changed how much conversation job1 has");
    // And the name is the one a resumed session opens with, not only the one the list shows.
    let resumed = sandbox.tau(&["again"], &["-r", "job1", "-p", "more work"], None);
    assert_eq!(resumed.status, 0, "{}", resumed.stderr);
    let kept = sandbox.sessions().into_iter().find(|session| session["id"] == "job1").unwrap_or_else(|| panic!("job1 is not listed"));
    assert_eq!(kept["name"].as_str(), Some("Payments retry"), "{kept}");

    // An ambiguous beginning is refused rather than guessed at.
    let ambiguous = sandbox.tau(&[], &["rename", "job", "anything"], None);
    assert_eq!(ambiguous.status, 1);
    assert!(ambiguous.stderr.contains("job"), "{}", ambiguous.stderr);

    // Nothing to name it with.
    let blank = sandbox.tau(&[], &["rename", "job10", "   "], None);
    assert_eq!(blank.status, 1);
    assert!(blank.stderr.contains("name"), "{}", blank.stderr);
    let untouched = sandbox.sessions().into_iter().find(|session| session["id"] == "job10").unwrap_or_else(|| panic!("job10 is not listed"));
    assert_eq!(untouched["name"].as_str(), None, "a refused rename wrote something: {untouched}");

    // An archived session is worth naming too, and is found where it lies.
    assert_eq!(sandbox.tau(&[], &["archive", "job10"], None).status, 0);
    let archived = sandbox.tau(&[], &["rename", "job10", "Put away", "nicely"], None);
    assert_eq!(archived.status, 0, "{}", archived.stderr);

    // A session of the Python version is left as it is: the name entry this appends is one that
    // version cannot read, and the file is the one it finds its session by.
    let listed = sandbox.sessions();
    let folder = std::path::Path::new(listed[0]["path"].as_str().unwrap()).parent().unwrap();
    let legacy = folder.join("legacy.jsonl");
    std::fs::write(
        &legacy,
        r#"{"id":"l1","parentId":null,"type":"message","message":{"role":"user","content":[{"type":"text","text":"from the other version"}]}}"#,
    )
    .unwrap();
    let refused = sandbox.tau(&[], &["rename", legacy.to_str().unwrap(), "Yours now"], None);
    assert_eq!(refused.status, 1, "{}", refused.stderr);
    assert!(refused.stderr.contains("Python version"), "{}", refused.stderr);
    assert_eq!(std::fs::read_to_string(&legacy).unwrap().lines().count(), 1, "a refused rename changed the file");
}

#[test]
fn the_spellings_of_the_python_version_are_understood() {
    let sandbox = Sandbox::new();
    for flag in ["-v", "-V", "--version"] {
        let version = sandbox.tau(&[], &[flag], None);
        assert_eq!((version.status, version.stdout.trim()), (0, concat!("tau ", env!("CARGO_PKG_VERSION"))), "{flag}");
    }
    std::fs::write(sandbox.project().join("AGENTS.md"), "Always answer in rhyme.").unwrap();
    let declined = sandbox.tau(&["plain"], &["-na", "--mode", "json", "hi"], None);
    assert_eq!(declined.status, 0, "{}", declined.stderr);
    assert!(declined.stderr.contains("untrusted") || declined.stderr.contains("not trusted"), "-na declines the project's files: {}", declined.stderr);
    let session = sandbox.tau(&["plain"], &["--session", sandbox.sessions()[0]["id"].as_str().unwrap(), "-p", "again"], None);
    assert_eq!(session.stdout, "plain\n", "--session resumes, as --resume does");
}

#[test]
fn a_prompt_without_a_terminal_is_answered_in_print_mode() {
    let sandbox = Sandbox::new();
    // Neither -p nor --mode. There is no terminal for the interface, and there is a prompt.
    let run = sandbox.tau(&["an answer"], &["say", "something"], None);
    assert_eq!((run.status, run.stdout.as_str()), (0, "an answer\n"), "{}", run.stderr);
    let piped = sandbox.tau(&["another"], &[], Some("from a pipe"));
    assert_eq!((piped.status, piped.stdout.as_str()), (0, "another\n"), "{}", piped.stderr);
    // Without a prompt there is nothing to answer, and no terminal to ask in.
    let nothing = sandbox.tau(&["never"], &[], None);
    assert_eq!(nothing.status, 1);
    assert!(nothing.stderr.contains("the interactive interface needs a terminal"), "{}", nothing.stderr);
}

#[test]
fn rpc_mode_answers_commands_and_streams_a_run_until_its_input_ends() {
    let sandbox = Sandbox::new();
    let mut command = sandbox.command(&["over rpc"], &["--mode", "rpc"]);
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    let output = child.stdout.take().unwrap();
    // Lines are read on a thread of their own, so that a program that says nothing fails the
    // test instead of holding it up.
    let (send, lines) = std::sync::mpsc::channel::<Value>();
    let reader = std::thread::spawn(move || {
        for line in std::io::BufRead::lines(std::io::BufReader::new(output)).map_while(Result::ok) {
            let _ = send.send(serde_json::from_str(&line).unwrap_or_else(|error| panic!("not JSON: {line}: {error}")));
        }
    });
    input.write_all(b"{\"id\":1,\"type\":\"get_state\"}\n{\"id\":2,\"type\":\"prompt\",\"message\":\"hi\"}\n").unwrap();
    input.flush().unwrap();
    let mut written = Vec::new();
    while !written.iter().any(|line: &Value| line["type"] == "agent_settled") {
        match lines.recv_timeout(std::time::Duration::from_secs(30)) {
            Ok(line) => written.push(line),
            Err(_) => {
                let _ = child.kill();
                panic!("the run did not settle; so far: {written:?}");
            }
        }
    }
    // The client goes away: the program says goodbye and ends.
    drop(input);
    let status = child.wait().unwrap();
    reader.join().unwrap();
    written.extend(lines.try_iter());

    assert_eq!(status.code(), Some(0));
    let response =
        |id: u64| written.iter().find(|line| line["type"] == "response" && line["id"] == id).unwrap_or_else(|| panic!("no response {id}: {written:?}"));
    let state = &response(1)["data"];
    assert_eq!(response(1)["success"], true);
    assert_eq!((state["cwd"].as_str(), state["messageCount"].as_u64()), (sandbox.project().to_str(), Some(0)));
    assert_eq!(response(2)["data"]["outcome"], "started");
    let answer = written.iter().rev().find(|line| line["type"] == "message_end" && line["message"]["role"] == "assistant").unwrap();
    assert_eq!(answer["message"]["content"][0]["text"], "over rpc");
    assert_eq!(written.last().unwrap()["type"], "session_shutdown", "{written:?}");
    assert_eq!(sandbox.sessions().len(), 1, "the conversation is on disk");
}

#[cfg(unix)]
#[test]
fn the_tau_you_type_starts_the_installed_build_except_to_change_it() {
    use std::os::unix::fs::PermissionsExt;

    let sandbox = Sandbox::new();
    let home = sandbox.root.path().join("user/.tau");
    std::fs::create_dir_all(home.join("bin")).unwrap();
    std::fs::create_dir_all(home.join("extensions")).unwrap();
    // A stand-in for the build `tau install` makes: it says what it was started with.
    let build = home.join("bin/tau");
    std::fs::write(&build, "#!/bin/sh\necho \"the installed build got: $* (TAU_NO_HANDOVER=$TAU_NO_HANDOVER)\"\n").unwrap();
    std::fs::set_permissions(&build, std::fs::Permissions::from_mode(0o755)).unwrap();
    let installed = |built_for: &str| {
        let list = serde_json::json!({"extensions": [{"name": "tau-ext-x", "source": "x", "path": "/x"}], "builtFor": built_for});
        std::fs::write(home.join("extensions/installed.json"), list.to_string()).unwrap();
    };
    let run = |arguments: &[&str]| {
        let mut command = sandbox.command(&["from the tau that was typed"], arguments);
        let output = command.env_remove("TAU_NO_HANDOVER").stdin(Stdio::null()).output().unwrap();
        (String::from_utf8_lossy(&output.stdout).into_owned(), String::from_utf8_lossy(&output.stderr).into_owned())
    };

    installed(env!("CARGO_PKG_VERSION"));
    // The build is told that it was handed over to by its first argument. Nothing is put
    // into its environment, which the commands it runs would inherit: a `tau` among them
    // must be handed over too.
    assert_eq!(run(&["-p", "hi there"]).0, "the installed build got: --handed-over -p hi there (TAU_NO_HANDOVER=)\n");
    assert_eq!(run(&["extensions"]).0, "the installed build got: --handed-over extensions (TAU_NO_HANDOVER=)\n");
    // A build that was handed over to does not hand over again, and does not take the mark
    // for something that was typed.
    assert_eq!(run(&["--handed-over", "-p", "hi"]).0, "from the tau that was typed\n");
    // Changing the build is not left to the build.
    let (out, err) = run(&["uninstall", "no-such-extension"]);
    assert!(out.is_empty() && err.contains("no extension named no-such-extension is installed"), "{out}{err}");
    let (out, err) = run(&["install", "no/such/directory"]);
    assert!(out.is_empty() && err.contains("could not open no/such/directory"), "{out}{err}");

    // A build made for another version of Tau is not started, and Tau says why.
    installed("0.0.1");
    let (out, err) = run(&["-p", "hi"]);
    assert_eq!(out, "from the tau that was typed\n");
    assert!(err.contains("the installed extensions were built for tau 0.0.1; this is"), "{err}");
    // With nothing installed there is nothing to start.
    std::fs::write(home.join("extensions/installed.json"), r#"{"extensions": [], "builtFor": null}"#).unwrap();
    assert_eq!(run(&["-p", "hi"]).0, "from the tau that was typed\n");
}

#[test]
fn of_several_that_choose_the_same_id_at_once_one_gets_it() {
    let sandbox = Sandbox::new();
    // Six programs at once, from two directories, all with the same id.
    std::fs::create_dir_all(sandbox.project().join("sub")).unwrap();
    let children: Vec<_> = (0..6)
        .map(|index| {
            let mut command = sandbox.command(&["done"], &["--session-id", "the-one", "-p", "work"]);
            if index % 2 == 1 {
                command.current_dir(sandbox.project().join("sub"));
            }
            command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
        })
        .collect();
    let outputs: Vec<_> = children.into_iter().map(|child| child.wait_with_output().unwrap()).collect();
    let won = outputs.iter().filter(|output| output.status.success()).count();
    let said: Vec<String> = outputs.iter().map(|output| String::from_utf8_lossy(&output.stderr).into_owned()).collect();
    // Every failure must be the refusal this test is about. Without this, a run that died for a
    // reason nobody was looking for -- a harness race over the scripted answer, once -- simply made
    // the counts wrong, and "expected 5 refusals, got 4" says nothing about what the sixth did
    // instead. Fail with the thing each one actually said.
    let other: Vec<&String> = said.iter().filter(|said| !said.is_empty() && !said.contains("A session with the id the-one already exists.")).collect();
    assert!(other.is_empty(), "runs failed for a reason other than the id being taken: {other:?}");
    assert_eq!(won, 1, "{said:?}");
    let refused = said.iter().filter(|said| said.contains("A session with the id the-one already exists.")).count();
    assert_eq!(refused, 5, "{said:?}");
    let all = sandbox.tau(&[], &["sessions", "--all", "--json"], None);
    let sessions: Vec<Value> = serde_json::from_str(&all.stdout).unwrap();
    assert_eq!(sessions.iter().filter(|session| session["id"] == "the-one").count(), 1);
}

#[test]
fn every_list_can_be_had_as_json() {
    let sandbox = Sandbox::new();
    for list in ["sessions", "models", "providers", "extensions"] {
        let run = sandbox.tau(&[], &[list, "--json"], None);
        assert_eq!(run.status, 0, "{list}: {}", run.stderr);
        let listed: Value = serde_json::from_str(&run.stdout).unwrap_or_else(|error| panic!("tau {list} --json: {error}: {}", run.stdout));
        assert!(listed.is_array() || listed.is_object(), "{list}");
    }
    let extensions: Value = serde_json::from_str(&sandbox.tau(&[], &["extensions", "--json"], None).stdout).unwrap();
    assert_eq!(extensions["installed"], serde_json::json!([]), "nothing is installed in a new home");
    assert_eq!(extensions["builtFor"], Value::Null);
    assert!(extensions["inThisTau"].is_array());
}

#[cfg(unix)]
#[test]
fn a_reader_that_goes_away_ends_a_listing_quietly() {
    let sandbox = Sandbox::new();
    // What `tau models --all --json | head -1` comes to: the reader closes the pipe while the
    // listing is still being written, and every write after that fails.
    //
    // The listing has to be longer than a pipe holds for the child to still be writing when the
    // reader goes away. The text form of this one is 64 KB and the buffer is 64 KB, so whether the
    // program was still writing when the close landed came down to scheduling — a test that passed
    // on an idle machine and failed under load. The JSON form is three times a buffer, and the
    // size is checked before the pipe is closed, so a listing that ever shrinks fails here by name
    // instead of turning into a flake. This is the same shape of mistake as a background job that
    // finishes before the assertion about it is made; see the journal.
    let whole = sandbox.tau(&[], &["models", "--all", "--json"], None);
    assert_eq!(whole.status, 0);
    assert!(whole.stdout.len() > 128 * 1024, "the listing is {} bytes; this test needs more than a pipe buffer (64 KB) of it", whole.stdout.len());

    let mut command = sandbox.command(&[], &["models", "--all", "--json"]);
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    drop(child.stdout.take());
    let output = child.wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stderr), "", "no panic, and nothing else is said about it");
    assert_eq!(output.status.code(), Some(141), "the status of a program that wrote into a closed pipe");
}

#[cfg(unix)]
#[test]
fn with_home_set_to_nothing_a_projects_directory_is_named_as_the_python_version_names_it() {
    // A short path, so that the directory's name is not cut and shows where it begins.
    let root = tempfile::Builder::new().prefix("t").tempdir_in("/tmp").unwrap();
    let base = root.path().canonicalize().unwrap();
    std::fs::create_dir_all(base.join("project")).unwrap();
    let script = base.join("script.json");
    std::fs::write(&script, r#"[{"text": "ok"}, {"text": "ok"}]"#).unwrap();
    let names = |home: &str, tau_home: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_tau"))
            .args(["-p", "hi"])
            .current_dir(base.join("project"))
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", home)
            .env("TAU_HOME", base.join(tau_home))
            .env("TAU_NO_HANDOVER", "1")
            .env("TAU_FAKE_PROVIDER", &script)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let projects = std::fs::read_dir(base.join(tau_home).join("sessions")).unwrap().flatten().filter(|entry| entry.path().is_dir());
        projects.map(|entry| entry.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>()
    };
    // The Python version takes the root directory for home then, so every path is under home.
    let unset = names("", "a");
    assert!(unset.len() == 1 && unset[0].starts_with("home-") && unset[0].contains("-project-"), "{unset:?}");
    // With a home that the project is not under, the name is the path's.
    let elsewhere = names(base.join("user").to_str().unwrap(), "b");
    assert!(elsewhere.len() == 1 && !elsewhere[0].starts_with("home-") && elsewhere[0].contains("-project-"), "{elsewhere:?}");
}

#[cfg(unix)]
#[test]
fn an_interrupt_stops_a_shell_command_that_was_given_as_the_prompt() {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    use std::time::{Duration, Instant};

    let sandbox = Sandbox::new();
    // The shell writes down which process it is, and then takes its time.
    let mut command = sandbox.command(&[], &["-p", "!echo $$ > shell.pid; sleep 30"]);
    let child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let started = Instant::now();
    let shell = loop {
        let written = std::fs::read_to_string(sandbox.project().join("shell.pid")).unwrap_or_default();
        if let Ok(pid) = written.trim().parse::<i32>() {
            break Pid::from_raw(pid);
        }
        assert!(started.elapsed() < Duration::from_secs(20), "the command never started");
        std::thread::sleep(Duration::from_millis(20));
    };
    kill(Pid::from_raw(i32::try_from(child.id()).unwrap()), Signal::SIGINT).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(started.elapsed() < Duration::from_secs(20), "Tau did not wait for the command to end by itself");
    // The command was stopped, not left behind.
    while kill(shell, None).is_ok() {
        assert!(started.elapsed() < Duration::from_secs(25), "the shell is still running");
        std::thread::sleep(Duration::from_millis(20));
    }
    // And the session was closed with the command in it.
    let sessions = sandbox.sessions();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    let saved = std::fs::read_to_string(sessions[0]["path"].as_str().unwrap()).unwrap();
    assert!(saved.contains("sleep 30") && saved.contains("\"cancelled\":true"), "{saved}");
}

#[cfg(unix)]
#[test]
fn a_terminate_or_a_hangup_signal_kills_the_shell_command_it_interrupts() {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    use std::time::{Duration, Instant};

    for (signal, status) in [(Signal::SIGTERM, 128 + 15), (Signal::SIGHUP, 128 + 1)] {
        let sandbox = Sandbox::new();
        let mut command = sandbox.command(&[], &["-p", "!echo $$ > shell.pid; sleep 30"]);
        let child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let started = Instant::now();
        let shell = loop {
            let written = std::fs::read_to_string(sandbox.project().join("shell.pid")).unwrap_or_default();
            if let Ok(pid) = written.trim().parse::<i32>() {
                break Pid::from_raw(pid);
            }
            assert!(started.elapsed() < Duration::from_secs(20), "the command never started");
            std::thread::sleep(Duration::from_millis(20));
        };
        kill(Pid::from_raw(i32::try_from(child.id()).unwrap()), signal).unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(status), "{signal}: {}", String::from_utf8_lossy(&output.stderr));
        assert!(started.elapsed() < Duration::from_secs(20), "{signal}: Tau did not wait for the command to end by itself");
        // The shell is not left running, orphaned in its own process group.
        while kill(shell, None).is_ok() {
            assert!(started.elapsed() < Duration::from_secs(25), "{signal}: the shell is still running");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(unix)]
#[test]
fn a_run_is_not_ended_by_a_standard_error_that_nobody_reads() {
    let sandbox = Sandbox::new();
    // Instructions of the project that nobody has decided about: print mode leaves them
    // out and says so on standard error.
    std::fs::write(sandbox.project().join("AGENTS.md"), "Always answer in rhyme.").unwrap();
    let said = sandbox.tau(&["hello"], &["-p", "say hello"], None);
    assert!(said.stderr.contains("AGENTS.md") || said.stderr.contains("trust"), "the test needs something on standard error: {:?}", said.stderr);

    // The same run with standard error as a pipe whose reading end is closed.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let mut command = sandbox.command(&["hello"], &["-p", "say hello"]);
    let output = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(writer).output().unwrap();
    assert_eq!((output.status.code(), String::from_utf8_lossy(&output.stdout).as_ref()), (Some(0), "hello\n"));
}

#[test]
fn a_name_left_out_by_flag_that_matches_nothing_is_said_out_loud() {
    // The stock binary has no extensions, which is the clearest place to check that an exclusion
    // nobody can satisfy is reported rather than swallowed: the flag was typed, a name was given,
    // and nothing in this build answers to it.
    let sandbox = Sandbox::new();
    let said = sandbox.tau(&["hello"], &["--without-extension", "search", "-p", "say hello"], None);
    assert_eq!(said.status, 0, "{}", said.stderr);
    assert_eq!(said.stdout, "hello\n");
    assert!(
        said.stderr.contains("search turned off by --without-extension names no extension of this build"),
        "the unmatched name passed without a word: {:?}",
        said.stderr
    );
}

#[test]
fn the_extensions_listing_shows_what_your_settings_leave_out() {
    let sandbox = Sandbox::new();
    // Nothing has made the home yet: a run creates it, and this writes settings before one.
    std::fs::create_dir_all(sandbox.tau_home()).unwrap();
    std::fs::write(sandbox.tau_home().join("config.toml"), "[extensions]\noff = [\"browser\"]\n").unwrap();
    let listed = sandbox.tau(&[], &["extensions", "--json"], None);
    assert_eq!(listed.status, 0, "{}", listed.stderr);
    let read: Value = serde_json::from_str(&listed.stdout).unwrap();
    let off = read["off"].as_array().unwrap_or_else(|| panic!("no `off` in {}", listed.stdout));
    assert_eq!(off.len(), 1, "{}", listed.stdout);
    assert_eq!(off[0]["name"], "browser");
    assert!(off[0]["source"].as_str().is_some_and(|source| source.ends_with("config.toml")), "{off:?}");
    // The name is shown apart, not subtracted: `tau extensions` is where you see what the binary has.
    assert!(
        read["inThisTau"].as_array().unwrap().is_empty(),
        "the stock build has no extensions to leave out, so nothing should appear as removed: {}",
        read["inThisTau"]
    );
}
#[test]
fn an_empty_script_file_fails_with_the_message_ci_saw() {
    // The diagnosis, proved: a child that reads the shared script while it is truncated gets an
    // empty file, and that produces the exact line from the ubuntu failure -- which is neither a
    // win nor the id refusal, so the counts came out wrong with no explanation.
    let sandbox = Sandbox::new();
    let mut command = sandbox.command(&["done"], &["-p", "work"]);
    std::fs::write(sandbox.root.path().join("script.json"), "").unwrap();
    let output = command.stdin(Stdio::null()).output().unwrap();
    let err = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!output.status.success(), "an empty script was somehow fine: {err}");
    assert!(err.contains("invalid fake provider script") && err.contains("EOF while parsing"), "{err}");
}

#[test]
fn building_a_command_twice_with_the_same_answers_leaves_the_script_alone() {
    // The fix itself: no truncation between two identical builds, which is what six spawned
    // children were racing against.
    let sandbox = Sandbox::new();
    let _ = sandbox.command(&["done"], &["-p", "work"]);
    let path = sandbox.root.path().join("script.json");
    let first = std::fs::metadata(&path).unwrap().modified().unwrap();
    let _ = sandbox.command(&["done"], &["-p", "work"]);
    assert_eq!(first, std::fs::metadata(&path).unwrap().modified().unwrap(), "the second build rewrote the file another child may be reading");
    // A different answer set still wins, so this is not just "never write again".
    let _ = sandbox.command(&["other"], &["-p", "work"]);
    assert!(std::fs::read_to_string(&path).unwrap().contains("other"));
}

/// The subcommands of the parser this binary actually has. They are taken from `Cli` rather than
/// written out here, because the claim of `tau completions` is that a script and the command line
/// cannot drift apart, and a test that keeps its own list of commands drifts on its own.
fn commands() -> Vec<String> {
    use clap::CommandFactory;
    let mut names: Vec<String> = tau_cli::Cli::command().get_subcommands().map(|subcommand| subcommand.get_name().to_owned()).collect();
    // `help` is added by clap when the command is built, which is after the list above is taken.
    names.push("help".to_owned());
    names.sort();
    names.dedup();
    names
}

/// How one generator writes a command it offers. Each shell is matched against its own form: a bare
/// `contains("login")` passes on a script that only mentions the word in another command's
/// description, and what has to be true is that the shell will offer `tau login`.
fn offered(shell: &str, name: &str) -> String {
    match shell {
        "zsh" => format!("'{name}:"),
        "bash" => format!("tau,{name})"),
        "fish" => format!("-a \"{name}\""),
        "elvish" => format!("cand {name} "),
        "powershell" => format!("::new('{name}'"),
        other => panic!("no form written for {other}"),
    }
}

#[test]
fn every_shell_script_offers_every_command_this_binary_has() {
    let sandbox = Sandbox::new();
    for shell in ["bash", "elvish", "fish", "powershell", "zsh"] {
        let printed = sandbox.tau(&[], &["completions", shell], None);
        assert_eq!(printed.status, 0, "{shell}: {}", printed.stderr);
        assert_eq!(printed.stderr, "", "{shell}: a completion script came with remarks of its own");
        for name in commands() {
            assert!(printed.stdout.contains(&offered(shell, &name)), "the {shell} script does not offer `tau {name}`");
        }
    }
}

#[test]
fn the_zsh_script_is_a_file_zsh_loads_and_completes_what_an_argument_is() {
    // `#compdef tau` is the line `compinit` reads to bind the function to the command. A script
    // without it is loaded and never called, which is how a completion installed under the wrong
    // name looks from the outside: there, silent, useless.
    let sandbox = Sandbox::new();
    let zsh = sandbox.tau(&[], &["completions", "zsh"], None);
    assert_eq!(zsh.status, 0, "{}", zsh.stderr);
    let first = zsh.stdout.lines().next().unwrap_or_default();
    assert_eq!(first, "#compdef tau", "zsh will not bind a script that does not begin this way");
    // An argument that is a path is completed as one; `--cwd <TAB>` has to give directories.
    for value in [":DIR:_files", ":PATH:_files"] {
        assert!(zsh.stdout.contains(value), "nothing completes as a path ({value}) in the zsh script");
    }
    // An option with a fixed set offers the set instead of accepting a word.
    assert!(zsh.stdout.contains("MODE:((text"), "--mode does not list its modes");
    assert!(zsh.stdout.contains(":(bash elvish fish powershell zsh)"), "`tau completions <TAB>` does not offer the shells");
}

#[test]
fn a_value_that_is_a_name_is_not_completed_as_a_file() {
    // A generator that knows nothing about an option's value offers a file name, which is right for
    // `--cwd` and noise for `--provider`. The arguments say which they are, and each shell writes
    // "not a file" in its own sign language: the lines are read one at a time rather than hunted for
    // a substring, because the spelling belongs to the generator and not to Tau.
    let sandbox = Sandbox::new();
    let spec = |shell: &str, marker: &str| -> String {
        let printed = sandbox.tau(&[], &["completions", shell], None);
        assert_eq!(printed.status, 0, "{shell}: {}", printed.stderr);
        printed.stdout.lines().find(|line| line.contains(marker)).unwrap_or_else(|| panic!("the {shell} script has no line mentioning {marker}")).to_owned()
    };
    // zsh: `_files -/` is directories, `_files` is files, and a name has nothing after its colon.
    assert!(spec("zsh", "--cwd=").contains("_files -/"), "a directory is not completed as one: {}", spec("zsh", "--cwd="));
    assert!(spec("zsh", "--output=").contains("_files"), "a file is not completed as one: {}", spec("zsh", "--output="));
    assert!(!spec("zsh", "--provider=").contains("_files"), "a provider name is completed as a file: {}", spec("zsh", "--provider="));
    // bash: the word you typed comes back as it was, instead of a listing.
    let bash = sandbox.tau(&[], &["completions", "bash"], None);
    let arm = bash.stdout.lines().position(|line| line.trim() == "--provider)").expect("no --provider arm in the bash script");
    assert!(bash.stdout.lines().nth(arm + 1).unwrap_or_default().contains("\"${cur}\""), "bash completed a provider as files");
    // fish: `-f` means no files, `-F` means files whatever was typed.
    assert!(spec("fish", "-l cwd ").contains("__fish_complete_directories"), "fish completed a directory as a plain word");
    let provider = spec("fish", "-l provider ");
    assert!(provider.contains(" -f") && !provider.contains(" -F"), "fish completed a provider name as a file: {provider}");
}

#[test]
fn a_shell_that_is_not_one_of_the_shells_is_answered_with_the_shells_that_are() {
    let sandbox = Sandbox::new();
    let refused = sandbox.tau(&[], &["completions", "tcsh"], None);
    assert_eq!(refused.status, 2, "stdout: {}\nstderr: {}", refused.stdout, refused.stderr);
    assert_eq!(refused.stdout, "", "a script was printed for a shell there is no script for");
    assert!(refused.stderr.contains("invalid value 'tcsh'"), "{}", refused.stderr);
    for shell in ["bash", "elvish", "fish", "powershell", "zsh"] {
        assert!(refused.stderr.contains(shell), "the refusal did not name {shell} as a choice: {}", refused.stderr);
    }
}

#[test]
fn printing_a_script_needs_no_provider_and_opens_no_session() {
    // No scripted model in the environment, nothing in the home: the command answers anyway,
    // because it is the parser speaking to the shell and it never reaches the session machinery.
    let sandbox = Sandbox::new();
    let mut command = sandbox.command(&[], &["completions", "zsh"]);
    command.env_remove("TAU_FAKE_PROVIDER");
    let output = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!((output.status.code(), stderr.as_str()), (Some(0), ""), "{}", stderr);
    assert!(String::from_utf8_lossy(&output.stdout).contains("_tau()"), "no zsh function was printed");
    assert_eq!(sandbox.sessions(), Vec::<Value>::new(), "a run that only prints a script left a session behind");
}
