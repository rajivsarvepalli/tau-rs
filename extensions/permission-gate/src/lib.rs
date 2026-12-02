//! Holds back shell commands that are hard to undo.
//!
//! `before_tool_call` runs before every tool. Answer `ToolGate::Block` and the tool does not
//! run: the model gets the reason as the tool's result, and can tell you about it.
//!
//! This is a speed bump for honest mistakes, not a sandbox. A shell has many ways to spell a
//! command, and this reads only the plain ones:
//!
//! - The line is cut into simple commands at `;`, `|`, `&`, new lines, parentheses and
//!   backticks, so a command inside `$( )` is looked at by itself.
//! - In each, the program is the first word that is not a variable assignment. A program
//!   that only runs another one (`sudo`, `env`, `xargs`, `ssh` and their like) is passed
//!   over, with its options. So a guarded program that is only named, as in `man rm`, holds
//!   nothing back.
//! - Text in quotes is one word. It is also read as a command line of its own, because so
//!   much can run it: `sh -c '...'`, `ssh host '...'`, `python -c '...'`. A few programs are
//!   known to take such text as text and nothing else: `echo`, `printf`, the grep family,
//!   and git where it takes a message or a pattern. What they are given in quotes is not
//!   read, so `git commit -m 'no more rm -rf'` is not stopped, unless the line hands text to
//!   something that runs it, as in `echo 'rm -rf x' | sh`.
//! - What the shell itself runs inside double quotes, in `$( )` or in backticks, is always
//!   read.
//!
//! Where it cannot tell, it holds back: `sudo -u root`, where `root` may be the value of
//! `-u` or the command, is read both ways.
//!
//! ```text
//! tau install extensions/permission-gate
//! tau "delete the build directory with rm -rf"
//! ```

use tau_coding::extensions::prelude::*;

/// Programs that only run another program, each with the number of words of its own that
/// may stand before that program: `timeout 10 make`, `ssh host make`, `docker exec app make`.
const RUNNERS: [(&str, usize); 24] = [
    ("sudo", 0),
    ("doas", 0),
    ("env", 0),
    ("nice", 0),
    ("ionice", 0),
    ("timeout", 1),
    ("xargs", 0),
    ("watch", 0),
    ("exec", 0),
    ("nohup", 0),
    ("command", 0),
    ("builtin", 0),
    ("eval", 0),
    ("time", 0),
    ("ssh", 1),
    ("docker", 3),
    ("podman", 3),
    ("kubectl", 3),
    ("busybox", 0),
    ("chroot", 1),
    ("flock", 1),
    ("nsenter", 0),
    ("stdbuf", 0),
    ("setsid", 0),
];
/// The words of the shell that stand directly before a command.
const KEYWORDS: [&str; 9] = ["if", "then", "else", "elif", "while", "until", "do", "!", "{"];
/// Programs that take text for a command line: the shells, and what hands text to one.
const RUN_TEXT: [&str; 14] = ["sh", "bash", "zsh", "dash", "ksh", "ash", "fish", "csh", "tcsh", "ssh", "eval", "su", "watch", "parallel"];
/// Programs that take text in quotes as text and nothing else.
const ONLY_TEXT: [&str; 6] = ["echo", "printf", "grep", "egrep", "fgrep", "rg"];
/// The commands of git whose text in quotes is a message or a pattern.
const GIT_TEXT: [&str; 9] = ["commit", "log", "grep", "tag", "notes", "stash", "merge", "show", "diff"];
/// The options of `find` that start a command in the middle of one.
const EXEC: [&str; 4] = ["-exec", "-execdir", "-ok", "-okdir"];
/// What ends a simple command.
const BREAKS: [char; 7] = [';', '|', '&', '\n', '(', ')', '`'];
/// How the names of disks start under `/dev/`, on Linux and macOS.
const DISKS: [&str; 12] = ["sd", "hd", "vd", "xvd", "nvme", "mmcblk", "loop", "md", "dm-", "mapper/", "disk", "rdisk"];

/// Whether a short flag (as in `-rf`) or its long form is among the options. They end at `--`.
fn has_flag(arguments: &[&str], short: &[char], long: &str) -> bool {
    let mut options = arguments.iter().take_while(|argument| **argument != "--");
    options.any(|argument| *argument == long || (argument.starts_with('-') && !argument.starts_with("--") && argument.contains(short)))
}

/// Whether a mode of `chmod` lets everyone read, write and run: 777 in digits, with or
/// without a digit in front, or the same in letters.
fn opens_everything(mode: &str) -> bool {
    let digits = mode.len() >= 3 && mode.len() <= 4 && mode.chars().all(|ch| ch.is_ascii_digit()) && mode.ends_with("777");
    digits || ["a+rwx", "a=rwx", "ugo+rwx", "ugo=rwx"].contains(&mode)
}

/// Why this program with these arguments is held back, if it is.
fn reason(program: &str, arguments: &[&str]) -> Option<&'static str> {
    let has = |word: &str| arguments.contains(&word);
    match program {
        "rm" if has_flag(arguments, &['r', 'R'], "--recursive") && has_flag(arguments, &['f'], "--force") => Some("rm with -r and -f deletes without asking"),
        "git"
            if has("push")
                && (has_flag(arguments, &['f'], "--force")
                    || arguments.iter().any(|argument| argument.starts_with("--force") || argument.starts_with('+'))) =>
        {
            Some("a forced push rewrites history on the remote")
        }
        "git" if has("reset") && has("--hard") => Some("git reset --hard throws away uncommitted work"),
        "chmod" if has_flag(arguments, &['R'], "--recursive") && arguments.iter().any(|mode| opens_everything(mode)) => {
            Some("chmod -R 777 opens everything to everyone")
        }
        "dd" if arguments.iter().any(|argument| argument.starts_with("of=")) => Some("dd overwrites whatever it is pointed at"),
        program if program.starts_with("mkfs") => Some("mkfs erases a file system"),
        _ => None,
    }
}

/// One simple command of a shell line.
#[derive(Debug, Default, PartialEq)]
struct Simple {
    words: Vec<String>,
    /// The texts that stood in quotes among the words, each with whether its quotes were
    /// double ones.
    quoted: Vec<(String, bool)>,
}

/// The simple commands of a shell line. Text in quotes belongs to its word, and is kept
/// beside the words as well.
fn commands(line: &str) -> Vec<Simple> {
    let (mut done, mut command, mut word) = (Vec::new(), Simple::default(), String::new());
    let mut rest = line;
    while let Some(ch) = rest.chars().next() {
        rest = &rest[ch.len_utf8()..];
        match ch {
            '\'' | '"' => {
                let (quoted, after) = rest.split_once(ch).unwrap_or((rest, ""));
                word.push_str(quoted);
                command.quoted.push((quoted.to_owned(), ch == '"'));
                rest = after;
            }
            // A backslash takes the next character as it is: `\rm` runs `rm`. Before a new
            // line it joins the two lines, and a shell drops both.
            '\\' => {
                let mut after = rest.chars();
                word.extend(after.next().filter(|next| *next != '\n'));
                rest = after.as_str();
            }
            // `>|` and `>&` are redirects, not the end of a command.
            '|' | '&' if word.ends_with('>') => {}
            ch if ch.is_whitespace() || BREAKS.contains(&ch) => {
                if !word.is_empty() {
                    command.words.push(std::mem::take(&mut word));
                }
                if BREAKS.contains(&ch) {
                    done.push(std::mem::take(&mut command));
                }
            }
            ch => word.push(ch),
        }
    }
    if !word.is_empty() {
        command.words.push(word);
    }
    done.push(command);
    done
}

/// What a shell runs inside text in double quotes: what stands in `$( )` and in backticks.
fn substitutions(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(['`', '$']) {
        let after = &rest[start + 1..];
        if rest[start..].starts_with('`') {
            let (inside, tail) = after.split_once('`').unwrap_or((after, ""));
            found.push(inside);
            rest = tail;
        } else if let Some(inside) = after.strip_prefix('(') {
            // Up to the parenthesis that closes this one.
            let mut depth = 1;
            let closes = |(_, ch): &(usize, char)| {
                depth += match ch {
                    '(' => 1,
                    ')' => -1,
                    _ => 0,
                };
                depth == 0
            };
            let end = inside.char_indices().find(closes).map_or(inside.len(), |(index, _)| index);
            found.push(&inside[..end]);
            rest = &inside[end..];
        } else {
            rest = after;
        }
    }
    found
}

/// Whether a word sets a variable for the command after it, as in `DEBUG=1 make`.
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| !name.is_empty() && name.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_'))
}

/// A word without the directories in front of it: `/bin/rm` is `rm`.
fn base(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or_default()
}

/// Where the command that a runner runs may start, among the words after the runner.
///
/// An option may take the next word as its value, and which options do cannot be told
/// without knowing every runner. So the word after an option is tried as the command, and
/// the one after it too. A word that follows no option is the command, once the runner's
/// `own` words are passed; those are tried as well, at no cost.
fn after_runner(words: &[&str], mut own: usize) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut after_option = false;
    for (index, word) in words.iter().enumerate() {
        if word.starts_with('-') {
            // `--user=root` has its value with it.
            after_option = !word.contains('=');
            continue;
        }
        starts.push(index);
        if after_option {
            after_option = false;
        } else if own == 0 {
            break;
        } else {
            own -= 1;
        }
    }
    starts
}

/// Why the command these words run is held back, if it is.
///
/// The program is the first word that is not a variable assignment or a word of the shell.
/// A program that only runs another one is passed over, with its options.
fn runs(words: &[&str]) -> Option<&'static str> {
    // `found[i]` is the answer for the words from `i` on. Worked out from the end, so each
    // is worked out once, however the runners are nested.
    let mut found: Vec<Option<&'static str>> = vec![None; words.len() + 1];
    for start in (0..words.len()).rev() {
        let (word, arguments) = (words[start], &words[start + 1..]);
        found[start] = if is_assignment(word) || KEYWORDS.contains(&word) {
            found[start + 1]
        } else if let Some((_, own)) = RUNNERS.iter().find(|(runner, _)| *runner == base(word)) {
            after_runner(arguments, *own).into_iter().find_map(|index| found[start + 1 + index])
        } else if arguments.is_empty() {
            // A program named alone does nothing. Text in quotes can be read as a line, and
            // a single word in quotes, as in `sh -c "rm"`, is no command to hold back.
            None
        } else {
            reason(base(word), arguments)
        };
    }
    found[0]
}

/// Whether the command these words run takes text in quotes as text and nothing else.
/// Where a runner's options can be read in more than one way, every reading must say so.
fn takes_only_text(words: &[&str]) -> bool {
    // `only[i]` is the answer for the words from `i` on, worked out from the end as in `runs`.
    // No words: nothing is run.
    let mut only = vec![true; words.len() + 1];
    for start in (0..words.len()).rev() {
        let (word, arguments) = (words[start], &words[start + 1..]);
        only[start] = if is_assignment(word) || KEYWORDS.contains(&word) {
            only[start + 1]
        } else if let Some((_, own)) = RUNNERS.iter().find(|(runner, _)| *runner == base(word)) {
            after_runner(arguments, *own).into_iter().all(|index| only[start + 1 + index])
        } else if base(word) == "git" {
            arguments.iter().find(|argument| !argument.starts_with('-')).is_some_and(|command| GIT_TEXT.contains(command))
        } else {
            ONLY_TEXT.contains(&base(word))
        };
    }
    only[0]
}

/// Whether a redirect of this command writes to a disk.
fn to_a_disk(words: &[&str]) -> bool {
    words.iter().enumerate().any(|(index, word)| {
        let Some((_, after)) = word.rsplit_once('>') else { return false };
        // `>file` and `> file` are the same redirect.
        let target = if after.is_empty() { words.get(index + 1).copied().unwrap_or_default() } else { after };
        target.strip_prefix("/dev/").is_some_and(|device| DISKS.iter().any(|disk| device.starts_with(disk)))
    })
}

/// Why the words of a simple command are held back, if they are.
fn held(words: &[&str]) -> Option<&'static str> {
    if to_a_disk(words) {
        return Some("a redirect to a disk overwrites it");
    }
    // `find . -exec rm -rf {} +` runs a command that starts in the middle of the words.
    let inside = words.iter().enumerate().filter(|(_, word)| EXEC.contains(word)).map(|(index, _)| index + 1);
    std::iter::once(0).chain(inside).find_map(|start| runs(&words[start..]))
}

/// Why a shell command line is held back, if it is.
fn guarded(line: &str) -> Option<&'static str> {
    let commands = commands(line);
    // Whether something on the line takes text and runs it: `echo '...' | sh`.
    let text_runs = commands.iter().flat_map(|command| &command.words).any(|word| RUN_TEXT.contains(&base(word)));
    commands.iter().find_map(|command| {
        let words: Vec<&str> = command.words.iter().map(String::as_str).collect();
        let reads_text = text_runs || !takes_only_text(&words);
        // The words as they stand, then the text in quotes: as a line of its own, or where
        // it is only text, the commands the shell itself runs inside it.
        held(&words).or_else(|| {
            command.quoted.iter().find_map(|(text, double)| match (reads_text, double) {
                (true, _) => guarded(text),
                (false, true) => substitutions(text).into_iter().find_map(guarded),
                (false, false) => None,
            })
        })
    })
}

struct PermissionGate;

impl Extension for PermissionGate {
    fn name(&self) -> &str {
        "permission-gate"
    }

    fn before_tool_call<'a>(&'a self, call: &'a ToolCall, _context: &'a ExtensionContext) -> BoxFuture<'a, ToolGate> {
        Box::pin(async move {
            let command = call.arguments.get("command").and_then(Value::as_str).unwrap_or_default();
            match guarded(command) {
                Some(reason) if call.name == "bash" => {
                    ToolGate::Block(format!("This command was not run: {reason}. If it is intended, ask the user to run it themselves."))
                }
                _ => ToolGate::Allow,
            }
        })
    }
}

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(PermissionGate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_coding::testing::ScriptedSession;
    use tau_coding::testing::fake::FakeTurn;

    #[test]
    fn the_guarded_commands_are_recognized_and_ordinary_ones_are_not() {
        let held = [
            "rm -rf build",
            "rm -fr build",
            "rm -r -f build",
            "rm --recursive --force build",
            "sudo rm -Rf /tmp/x",
            "cd src && rm -rf target",
            "sh -c 'rm -rf build'",
            "/bin/rm -rf build",
            "git push --force",
            "git push -f origin main",
            "git push --force-with-lease origin main",
            "git reset --hard HEAD~1",
            "chmod -R 777 .",
            "dd if=/dev/zero of=/dev/disk2",
            "mkfs.ext4 /dev/sdb1",
        ];
        for command in held {
            assert!(guarded(command).is_some(), "{command} should be held back");
        }
        let allowed = [
            "rm notes.txt",
            "rm -r build",
            "rm -f notes.txt",
            "git push origin main",
            "git reset HEAD notes.txt",
            "chmod 644 notes.txt",
            "chmod -R 755 scripts",
            "dd if=image.iso | sha256sum",
            "grep -rf patterns.txt src",
            "cargo test --workspace",
            "ls -la",
        ];
        for command in allowed {
            assert_eq!(guarded(command), None, "{command} should run");
        }

        // The same, spelled another way. The lines are made from the ones above.
        let forced = held.iter().find(|command| command.ends_with(" -f origin main")).copied().unwrap_or_default();
        let erases = held.iter().find(|command| command.ends_with("/dev/sdb1")).copied().unwrap_or_default();
        let disk = held.iter().find_map(|command| command.split_once(" of=")).map(|(_, disk)| disk).unwrap_or_default();
        let (tool, _) = erases.split_once(' ').unwrap_or_default();
        let name = tool.split('.').next().unwrap_or_default();
        assert!(!forced.is_empty() && !name.is_empty() && disk.starts_with("/dev/"));
        let held = [
            forced.replace(" -f ", " -fu "),
            forced.replace(" -f ", " -uf "),
            forced.replace(" -f origin main", " origin +main"),
            forced.replace(" -f origin main", " origin main --force"),
            format!("sudo {erases}"),
            format!("dd if=image.iso > {disk}"),
            format!("cat image.iso >{disk}"),
            format!("cat image.iso >> \"{disk}\""),
            format!("gunzip -c image.gz > {}", disk.replace("disk2", "nvme0n1")),
            // A redirect that overwrites on purpose, and one that takes both outputs.
            format!("cat image.iso >| {disk}"),
            format!("cat image.iso >& {disk}"),
            format!("cat image.iso &> {disk}"),
            // A line that goes on after a backslash is one line.
            forced.replace(" -f origin main", " \\\n--force"),
            "chmod -R a+rwx .".to_owned(),
            "chmod -R ugo=rwx .".to_owned(),
            "chmod -R 1777 shared".to_owned(),
        ];
        for command in held {
            assert!(guarded(&command).is_some(), "{command} should be held back");
        }
        // And the same words where nothing runs them.
        let allowed = [
            forced.replace(" -f ", " -u "),
            forced.replace(" -f ", " --follow-tags "),
            format!("grep -n {name} README.md"),
            format!("grep -n \"{name}\" README.md"),
            format!("man {name}"),
            format!("which {tool}"),
            format!("cat docs/{name}-notes.md"),
            format!("make 2> {}", disk.replace("disk2", "null")),
            format!("echo done > {}", disk.replace("disk2", "stderr")),
            format!("echo done > {}", disk.replace("disk2", "shm/done")),
            // A runner's command is the word after its options, not any word after it.
            format!("sudo apt-get install e2fsprogs {tool} dosfstools"),
            format!("xargs grep -l {tool} docs"),
            // Text in quotes on a line that runs no text is only a word.
            format!("git log --grep=\"{}\"", forced.replace(" -f origin main", " --force")),
            format!("echo \"cat image.iso > {disk}\" >> notes.md"),
            "chmod -R a+rx .".to_owned(),
            "chmod -R u+rwx .".to_owned(),
            "make 2>&1".to_owned(),
        ];
        for command in allowed {
            assert_eq!(guarded(&command), None, "{command} should run");
        }
    }

    #[test]
    fn a_command_is_read_where_it_runs_not_where_it_is_named() {
        let held = [
            "out=$(rm -rf build 2>&1)",
            "echo `rm -rf build`",
            "\\rm -rf build",
            "rm -rf \"my dir\"",
            "rm -r --force build",
            "FORCE=1 rm -rf build",
            "sudo -u root rm -rf build",
            "sudo --user root rm -rf build",
            "sudo --user=root rm -rf build",
            "sudo -nu root rm -rf build",
            "sudo -E -H rm -rf build",
            "sudo -- rm -rf build",
            "sudo -n /bin/rm -rf build",
            "timeout --signal KILL 5 rm -rf build",
            "timeout -k 5 .5 rm -rf build",
            "ssh deploy@host rm -rf /srv/releases",
            "ssh -t -p 2222 host rm -rf /srv/releases",
            "xargs -n 1 rm -rf",
            "sudo sudo sudo sudo sudo sudo sudo sudo sudo sudo sudo sudo sudo sudo sudo sudo rm -rf build",
            "env -i PATH=/bin rm -rf build",
            "timeout 10 nice -n 5 rm -rf build",
            "find . -name '*.o' | xargs -0 rm -rf",
            "find . -name target -exec rm -rf {} +",
            "if [ -d build ]; then rm -rf build; fi",
            "for d in a b; do rm -rf $d; done",
            "ssh host 'cd /srv && rm -rf releases'",
            "bash -lc \"cd x && rm -rf y\"",
            "echo 'rm -rf build' | sh",
            "docker exec app sh -c 'rm -rf /data'",
            // A program that runs another one somewhere else is a runner too.
            "docker exec -it app rm -rf /data",
            "docker compose run --rm web rm -rf /data",
            "kubectl exec -n prod pod-1 -- rm -rf /data",
            "busybox rm -rf build",
            // What the shell runs inside double quotes runs, whatever the text is for.
            "git commit -m \"$(rm -rf build)\"",
            "echo \"`rm -rf build`\"",
            "x=\"$(rm -rf build)\"",
            // Text in quotes that is given to anything but a program known to only print
            // or search it.
            "python3 -c \"import os; os.system('rm -rf build')\"",
            "tmux send-keys 'rm -rf build' Enter",
            "git submodule foreach 'rm -rf build'",
            "bash -c \"echo 'rm -rf x' | sh\"",
            "rm -rf \\\n  build",
            "rm \\\n-rf build",
            "dd if=\"$IMAGE\" of=\"$DISK\"",
            "chmod -R 0777 \"$dir\"",
        ];
        for command in held {
            assert!(guarded(command).is_some(), "{command} should be held back");
        }
        let allowed = [
            "rm -f $(ls -tr | head -5)",
            "rm -f $(find . -name '*.tmp' -print)",
            "rm -f -- -r",
            "echo rm -rf build",
            "man rm",
            "# rm -rf build",
            "grep -n \"rm\" notes.txt",
            "git commit -m 'remove the rm -rf call'",
            "git commit -m 'rm -rf build is no longer run by the Makefile'",
            "grep -rn \"rm -rf\" scripts/",
            "echo 'rm -rf build'",
            "sudo echo rm -rf build",
            "ssh host echo rm -rf build",
            "printf '%s\\n' 'rm -rf build'",
            "rg -n 'rm -rf' docs",
            "ssh host 'echo \"rm -rf x\"'",
            "x='rm -rf build'",
            "sudo git commit -m 'drop the rm -rf step'",
            "docker run img ls -la /data",
            "echo \"it costs $5 (about) to rm -rf nothing\"",
            "sudo -u root ls -rf",
            "command -v rm",
            "sudo",
            "find . -name '*.rs' -exec grep -rf patterns.txt {} +",
        ];
        for command in allowed {
            assert_eq!(guarded(command), None, "{command} should run");
        }
    }

    #[test]
    fn a_line_is_cut_into_simple_commands_that_keep_their_text_in_quotes() {
        let cut = |line: &str| {
            commands(line).into_iter().filter(|command| !command.words.is_empty()).map(|command| (command.words.join(" "), command.quoted)).collect::<Vec<_>>()
        };
        let words = |line: &str| cut(line).into_iter().map(|(words, _)| words).collect::<Vec<_>>();
        assert_eq!(words("a b; c | d && e"), ["a b", "c", "d", "e"]);
        assert_eq!(words("x=$(a b) `c`"), ["x=$", "a b", "c"]);
        // A redirect is no end of a command, whatever follows its `>`; a line that goes on
        // after a backslash is one line.
        assert_eq!(words("a >| b; c 2>&1 | d"), ["a > b", "c 2>1", "d"]);
        assert_eq!(words("a \\\n-b c"), ["a -b c"]);
        // Text in quotes is part of its word, and is kept with the kind of its quotes.
        let text = |text: &str, double: bool| vec![(text.to_owned(), double)];
        assert_eq!(cut("sh -c 'a; b'"), [("sh -c a; b".to_owned(), text("a; b", false))]);
        assert_eq!(cut("say \"so 'they' say\" now"), [("say so 'they' say now".to_owned(), text("so 'they' say", true))]);
        assert_eq!(cut("never 'closed"), [("never closed".to_owned(), text("closed", false))]);
        // What a shell runs inside double quotes.
        assert_eq!(substitutions("made $(date +%F) by `whoami` for $USER"), ["date +%F", "whoami"]);
        assert_eq!(substitutions("$(a $(b) c) d"), ["a $(b) c"]);
        assert_eq!(substitutions("never $(closed"), ["closed"]);
        assert!(substitutions("it costs $5 (about)").is_empty());
    }

    #[test]
    fn a_few_programs_take_text_in_quotes_as_text_and_nothing_else() {
        let only_text = |line: &str| takes_only_text(&line.split(' ').collect::<Vec<_>>());
        for line in ["echo x", "printf %s x", "grep -rn x .", "sudo echo x", "git commit -m x", "git --no-pager log --grep x", "FOO=1 rg x", "xargs grep x"] {
            assert!(only_text(line), "{line}");
        }
        // Anything else may run what it is given, git too where it runs commands.
        for line in ["python3 -c x", "tmux send-keys x", "git submodule foreach x", "git rebase -x x main", "git -C sub commit -m x", "xargs sh -c x", "make x"]
        {
            assert!(!only_text(line), "{line}");
        }
        // After an option of a runner, which word is the command cannot be told: `root` may
        // be it. So this is not known to take text only, and text in quotes is read.
        assert!(!only_text("sudo -u root echo x"));
        assert!(guarded("sudo -u root echo 'rm -rf build'").is_some());
        assert_eq!(guarded("sudo echo 'rm -rf build'"), None);
    }

    #[test]
    fn no_line_however_odd_makes_the_gate_fail_or_take_long() {
        let odd = ["", "'", "\"", "\\", "$(", "`", "\"$(\"$(\"$(", "sudo", "sudo -u", ">", "> ", "é'ü\"ß`", "a\u{0}b"];
        for line in odd {
            let _ = guarded(line);
        }
        // Long and deep lines are read in the time their length asks for.
        let started = std::time::Instant::now();
        let _ = guarded(&"sudo -u ".repeat(5_000));
        let _ = guarded(&"\"'".repeat(5_000));
        let _ = guarded(&"$(".repeat(5_000));
        let _ = guarded(&format!("{}rm -rf x", "sudo docker run ".repeat(2_000)));
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn a_guarded_command_does_not_run_and_the_model_is_told_why() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![
            FakeTurn::tool_call("bash", json!({"command": "rm -rf keep", "description": "Cleaning up"})),
            FakeTurn::tool_call("bash", json!({"command": "ls", "description": "Listing"})),
            FakeTurn::text("Done."),
        ];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        std::fs::create_dir(scripted.cwd.join("keep"))?;
        scripted.ask("clean up").await?;
        assert!(scripted.cwd.join("keep").is_dir(), "the command must not have run");
        let results = scripted.tool_results();
        let told = "This command was not run: rm with -r and -f deletes without asking. If it is intended, ask the user to run it themselves.";
        assert_eq!(results[0], (told.to_owned(), true));
        assert_eq!(results[1], ("keep\n".to_owned(), false), "an ordinary command runs as usual");
        Ok(())
    }
}
