//! CPZed (D4): threads that run on another machine. On the MBP every session
//! thread is `ssh -t studio.local 'zsh -lc "claude attach <id>"'`; the sessions,
//! the collector, gh auth and the workstreams file live on that host, so the
//! collector runs there over ssh. Pure (no gpui): the parsing, the per-host
//! grouping and the tree merge are unit tests.

use std::collections::BTreeMap;

use crate::scope::is_valid_session_id;

/// A session of a thread that is ssh-wrapped to the target `host` (a key: the host name
/// plus the thread's connection options, see [`parse_ssh_attach`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshAttach {
    pub host: String,
    pub id: String,
}

/// Splits `text` into words, honouring single quotes, double quotes and
/// backslash escapes outside single quotes. An unterminated quote ends the
/// word at the end of the text.
fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            (Some(_), c) => current.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                started = true;
            }
            (None, '\\') => {
                started = true;
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            (None, c) if c.is_whitespace() => {
                if started {
                    out.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            (None, c) => {
                current.push(c);
                started = true;
            }
        }
    }
    if started {
        out.push(current);
    }
    out
}

/// Re-splits every word that still holds whitespace (a quoted remote command inside a
/// quoted remote command), at most `depth` levels deep.
fn flatten(tokens: &[String], depth: usize) -> Vec<String> {
    tokens
        .iter()
        .flat_map(|token| {
            if depth > 0 && token.contains(char::is_whitespace) {
                flatten(&words(token), depth - 1)
            } else {
                vec![token.clone()]
            }
        })
        .collect()
}

/// ssh flags that take a value (`-o BatchMode=yes`, `-p 22`, `-i key`, ...).
const SSH_VALUE_FLAGS: &str = "BbcDEeFIiJLlmOopQRSWw";
/// The separator inside a target key (`host` + `\u{1f}` + option args).
const SEP: char = '\u{1f}';

fn is_plain_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 128
        && !host.starts_with('-')
        && host.chars().filter(|c| *c == '@').count() <= 1
        && !host.starts_with('@')
        && !host.ends_with('@')
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '@'))
}

/// `-o` keys that name where to connect and as whom. Anything else (above all
/// `ProxyCommand`, `LocalCommand`, `PermitLocalCommand`) makes the thread unparseable.
/// `BatchMode` and `ConnectTimeout` are accepted and dropped: the runner forces its own.
const KEPT_O_KEYS: &[&str] = &[
    "port",
    "user",
    "identityfile",
    "identitiesonly",
    "proxyjump",
    "hostname",
    "hostkeyalias",
    "userknownhostsfile",
    // Harmless connection tuning (reviewed, CPZED-D4b). Nothing here runs a command,
    // forwards a port or reads another config file.
    "stricthostkeychecking",
    "serveraliveinterval",
    "serveralivecountmax",
    "compression",
    "addkeystoagent",
];
const DROPPED_O_KEYS: &[&str] = &["batchmode", "connecttimeout"];

fn safe_value(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && !value.starts_with('-')
        && value.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(
                    c,
                    '.' | '-' | '_' | '@' | ':' | '/' | '~' | '+' | '%' | ',' | '='
                )
        })
}

/// The connection arguments (`["-p", "2222"]`) for one kept ssh option, `Ok(None)`
/// for one that is dropped on purpose, `Err(())` for one that must reject the command.
fn option_args(flag: char, value: &str) -> Result<Option<[String; 2]>, ()> {
    let pair = |flag: char| Some([format!("-{flag}"), value.to_string()]);
    match flag {
        'p' if !value.is_empty()
            && value.len() <= 5
            && value.chars().all(|c| c.is_ascii_digit()) =>
        {
            Ok(pair('p'))
        }
        'i' | 'J' | 'l' if safe_value(value) => Ok(pair(flag)),
        'o' => {
            let (key, val) = value.split_once('=').ok_or(())?;
            let key = key.to_ascii_lowercase();
            if DROPPED_O_KEYS.contains(&key.as_str()) {
                Ok(None)
            } else if KEPT_O_KEYS.contains(&key.as_str()) && safe_value(val) {
                Ok(pair('o'))
            } else {
                Err(())
            }
        }
        'p' | 'i' | 'J' | 'l' => Err(()),
        // Everything else (-L, -D, -c, -E, ...) does not change the endpoint.
        _ => Ok(None),
    }
}

/// A target key: a host `[user@]name` followed by the kept connection options
/// (`-p`, `-i`, `-J`, `-l`, `-o`), `SEP`-joined. Safe to pass to `ssh` as arguments.
pub fn is_valid_host(target: &str) -> bool {
    let mut parts = target.split(SEP);
    let Some(host) = parts.next() else {
        return false;
    };
    let rest: Vec<&str> = parts.collect();
    is_plain_host(host)
        && rest.len().is_multiple_of(2)
        && rest.chunks(2).all(|pair| {
            let flag = pair[0].strip_prefix('-').and_then(|f| f.chars().next());
            pair[0].len() == 2
                && flag.is_some_and(|flag| matches!(option_args(flag, pair[1]), Ok(Some(_))))
        })
}

/// The host name of a target key (what banners show).
pub fn target_host(target: &str) -> &str {
    target.split(SEP).next().unwrap_or(target)
}

/// The connection arguments of a target key, in order (`-p 2222 -J jump`).
pub fn target_options(target: &str) -> Vec<String> {
    target.split(SEP).skip(1).map(str::to_owned).collect()
}

/// The ssh target and `claude attach <id>` id of an ssh-wrapped attach command, with
/// or without `-t`, with `-o`/`-p`/... options, and a quoted `zsh -lc "claude attach
/// <id>"` remote command. `host` is the target key: the host plus the thread's
/// `-p`/`-i`/`-J`/`-l`/safe `-o` options, so a non-default port, user or jump host
/// reaches the same endpoint. Anything else (a local command, an unrelated ssh
/// command, an unsafe host, option or id) is `None`.
pub fn parse_ssh_attach(command: &str) -> Option<SshAttach> {
    let tokens = words(command);
    let mut iter = tokens.iter();
    let program = iter.next()?;
    if program.rsplit('/').next() != Some("ssh") {
        return None;
    }
    let mut host = None;
    let mut options: Vec<String> = Vec::new();
    let mut rest: Vec<String> = Vec::new();
    while let Some(word) = iter.next() {
        if host.is_some() {
            rest.push(word.clone());
            continue;
        }
        if word == "--" {
            continue;
        }
        if let Some(flags) = word.strip_prefix('-').filter(|f| !f.is_empty()) {
            let mut chars = flags.char_indices();
            while let Some((index, flag)) = chars.next() {
                if SSH_VALUE_FLAGS.contains(flag) {
                    // `-oFoo=bar` carries its value; `-o Foo=bar` takes the next word.
                    let attached = &flags[index + flag.len_utf8()..];
                    let value = if attached.is_empty() {
                        iter.next().cloned().unwrap_or_default()
                    } else {
                        attached.to_string()
                    };
                    match option_args(flag, &value) {
                        Ok(Some([name, value])) => {
                            options.push(name);
                            options.push(value);
                        }
                        Ok(None) => {}
                        Err(()) => return None,
                    }
                    break;
                }
            }
            continue;
        }
        host = Some(word.clone());
    }
    let host = host.filter(|host| is_plain_host(host))?;
    let remote = flatten(&rest, 3);
    let id = remote.windows(3).enumerate().find_map(|(at, window)| {
        let program = window[0].rsplit('/').next().unwrap_or(&window[0]);
        // The id ends the command: nothing may follow it.
        (program == "claude" && window[1] == "attach" && at + 3 == remote.len())
            .then(|| window[2].clone())
    })?;
    if !is_valid_session_id(&id) {
        return None;
    }
    let mut target = host;
    for option in options {
        target.push(SEP);
        target.push_str(&option);
    }
    Some(SshAttach { host: target, id })
}

const PREFIX: &str = "ssh:";

/// A collector session reference: the plain id for a local session, or
/// `ssh:<host>:<id>` for one that lives on `host`. This is the unit the stores
/// pass around, so a mixed set keeps knowing where each session runs.
pub fn qualify(host: Option<&str>, id: &str) -> String {
    match host {
        Some(host) => format!("{PREFIX}{host}:{id}"),
        None => id.to_string(),
    }
}

/// The host and bare id of a session reference.
pub fn split_ref(reference: &str) -> (Option<&str>, &str) {
    reference
        .strip_prefix(PREFIX)
        .and_then(|rest| rest.rsplit_once(':'))
        .map_or((None, reference), |(host, id)| (Some(host), id))
}

/// Whether `reference` is safe to put on a command line.
pub fn is_valid_ref(reference: &str) -> bool {
    match split_ref(reference) {
        (Some(host), id) => is_valid_host(host) && is_valid_session_id(id),
        (None, id) => is_valid_session_id(id) && !reference.starts_with(PREFIX),
    }
}

/// The references of one terminal: its local attach id, or its ssh host and id.
pub fn reference_of_command(command: &str, local_id: Option<&str>) -> Option<String> {
    if let Some(ssh) = parse_ssh_attach(command) {
        return Some(qualify(Some(&ssh.host), &ssh.id));
    }
    local_id.map(|id| qualify(None, id))
}

/// `refs` grouped by host (`None` = this machine), local first, each group's bare
/// ids in input order, deduplicated. One collector call per group.
pub fn group_by_host(refs: &[String]) -> Vec<(Option<String>, Vec<String>)> {
    let mut groups: BTreeMap<Option<String>, Vec<String>> = BTreeMap::new();
    for reference in refs.iter().filter(|r| is_valid_ref(r)) {
        let (host, id) = split_ref(reference);
        let ids = groups.entry(host.map(str::to_owned)).or_default();
        if !ids.iter().any(|existing| existing == id) {
            ids.push(id.to_string());
        }
    }
    groups.into_iter().collect()
}

/// The one host every ssh-wrapped attach command in `commands` points to, when
/// there is at least one and no local `claude attach` among them. A tree with no
/// session scope (`--all`) runs there too.
pub fn sole_host<'a>(
    commands: impl IntoIterator<Item = &'a str>,
    is_local_attach: impl Fn(&str) -> bool,
) -> Option<String> {
    let mut sole: Option<String> = None;
    for command in commands {
        if let Some(ssh) = parse_ssh_attach(command) {
            match &sole {
                None => sole = Some(ssh.host),
                Some(host) if *host == ssh.host => {}
                Some(_) => return None,
            }
        } else if is_local_attach(command) {
            return None;
        }
    }
    sole
}

/// `sole_host` over the saved restore states `(terminal id, init command)` of the OPEN
/// terminals only: a closed or orphaned state (no id in `open`) is ignored.
pub fn sole_open_host<'a>(
    states: impl IntoIterator<Item = (&'a str, &'a str)>,
    open: impl Fn(&str) -> bool,
    is_local_attach: impl Fn(&str) -> bool,
) -> Option<String> {
    sole_host(
        states
            .into_iter()
            .filter(|(id, _)| open(id))
            .map(|(_, command)| command),
        is_local_attach,
    )
}

/// Merges the JSON trees several hosts printed into one: the first is the base;
/// later workstreams (by `id`), unfiled PRs (by `ref`) and `scope.resolved` entries
/// are added when missing; `stale` is true when any is.
pub fn merge_trees(texts: &[String]) -> Result<String, String> {
    use serde_json::Value;
    let mut values = texts
        .iter()
        .map(|text| serde_json::from_str::<Value>(text).map_err(|error| error.to_string()));
    let Some(first) = values.next() else {
        return Err("nothing to merge".into());
    };
    let mut base = first?;
    for next in values {
        let next = next?;
        for (key, identity) in [("workstreams", "id"), ("unfiled", "ref")] {
            let Some(extra) = next.get(key).and_then(Value::as_array) else {
                continue;
            };
            let Some(base_object) = base.as_object_mut() else {
                return Err("tree is not an object".into());
            };
            let target = base_object
                .entry(key)
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(target) = target.as_array_mut() {
                for item in extra {
                    let id = item.get(identity);
                    if !target.iter().any(|have| have.get(identity) == id) {
                        target.push(item.clone());
                    }
                }
            }
        }
        if let Some(resolved) = next
            .pointer("/scope/resolved")
            .and_then(Value::as_object)
            .cloned()
        {
            if let Some(object) = base.as_object_mut() {
                let scope = object
                    .entry("scope")
                    .or_insert_with(|| Value::Object(Default::default()));
                if let Some(scope) = scope.as_object_mut() {
                    let target = scope
                        .entry("resolved")
                        .or_insert_with(|| Value::Object(Default::default()));
                    if let Some(target) = target.as_object_mut() {
                        for (id, identities) in resolved {
                            target.entry(id).or_insert(identities);
                        }
                    }
                }
            }
        }
        if next.get("stale").and_then(Value::as_bool) == Some(true)
            && let Some(object) = base.as_object_mut()
        {
            object.insert("stale".into(), Value::Bool(true));
        }
    }
    serde_json::to_string(&base).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ssh(command: &str) -> Option<(String, String)> {
        parse_ssh_attach(command).map(|a| (a.host, a.id))
    }

    fn some(host: &str, id: &str) -> Option<(String, String)> {
        Some((host.to_string(), id.to_string()))
    }

    #[test]
    fn the_real_mbp_form_parses_with_and_without_t() {
        assert_eq!(
            ssh(r#"ssh -t studio.local 'zsh -lc "claude attach 4b8df0d3"'"#),
            some("studio.local", "4b8df0d3")
        );
        assert_eq!(
            ssh(r#"ssh studio.local 'zsh -lc "claude attach 4b8df0d3"'"#),
            some("studio.local", "4b8df0d3")
        );
        assert_eq!(
            ssh(r#"ssh -tt jclyons@studio.local "zsh -lc 'claude attach 4b8df0d3'""#),
            some("jclyons@studio.local", "4b8df0d3")
        );
    }

    #[test]
    fn options_with_values_are_skipped() {
        assert_eq!(
            ssh(
                r#"/usr/bin/ssh -o BatchMode=yes -oConnectTimeout=3 -p 2222 -i /k/id -t studio 'zsh -lc "claude attach a1-b2"'"#
            ),
            some("studio\u{1f}-p\u{1f}2222\u{1f}-i\u{1f}/k/id", "a1-b2")
        );
        assert_eq!(
            ssh(r#"ssh -tp 22 studio 'claude attach a1'"#),
            some("studio\u{1f}-p\u{1f}22", "a1")
        );
        assert_eq!(
            ssh(r#"ssh -t studio zsh -lc 'claude attach a1'"#),
            some("studio", "a1")
        );
    }

    #[test]
    fn connection_options_are_kept_in_the_target_and_unsafe_ones_reject_the_command() {
        let a = parse_ssh_attach(
            "ssh -t -p 2222 -J jump.example -l bob -i ~/.ssh/k -o StrictHostKeyChecking=no studio 'claude attach a1'",
        );
        assert!(a.is_some(), "StrictHostKeyChecking is a harmless option");
        let a = parse_ssh_attach(
            "ssh -t -p 2222 -J jump.example -l bob -i ~/.ssh/k -o BatchMode=yes -o Port=22 studio 'claude attach a1'",
        )
        .expect("parses");
        assert_eq!(a.id, "a1");
        assert_eq!(target_host(&a.host), "studio");
        assert_eq!(
            target_options(&a.host),
            [
                "-p",
                "2222",
                "-J",
                "jump.example",
                "-l",
                "bob",
                "-i",
                "~/.ssh/k",
                "-o",
                "Port=22"
            ]
        );
        assert!(is_valid_host(&a.host));
        // Different options mean a different endpoint, so a different group.
        let b = parse_ssh_attach("ssh -t studio 'claude attach a1'").expect("parses");
        assert_ne!(a.host, b.host);
        assert_eq!(b.host, "studio");
        for bad in [
            "ssh -o ProxyCommand=evil studio 'claude attach a1'",
            "ssh -oLocalCommand=x studio 'claude attach a1'",
            "ssh -p abc studio 'claude attach a1'",
            "ssh -J -oX=1 studio 'claude attach a1'",
            "ssh -i 'a b' studio 'claude attach a1'",
            "ssh -o ForwardAgent=yes studio 'claude attach a1'",
            "ssh -o RemoteCommand=x studio 'claude attach a1'",
            "ssh -o PermitLocalCommand=yes studio 'claude attach a1'",
            "ssh -o LocalForward=1:h:2 studio 'claude attach a1'",
            "ssh -o RemoteForward=1:h:2 studio 'claude attach a1'",
            "ssh -o DynamicForward=1080 studio 'claude attach a1'",
            "ssh -o Include=/etc/x studio 'claude attach a1'",
            "ssh -o Match=all studio 'claude attach a1'",
            "ssh -o Compression=$(id) studio 'claude attach a1'",
        ] {
            assert_eq!(parse_ssh_attach(bad), None, "{bad}");
        }
        assert!(!is_valid_host("studio\u{1f}-o\u{1f}ProxyCommand=x"));
        assert!(!is_valid_host("studio\u{1f}-p"));
    }

    #[test]
    fn a_closed_local_attach_does_not_turn_the_host_off() {
        let local = |c: &str| c.starts_with("claude attach");
        let states = [
            ("open1", "ssh -t studio 'claude attach a1'"),
            ("open2", "ssh -t studio 'claude attach a2'"),
            ("closed", "claude attach zz9"),
        ];
        let open = |id: &str| id.starts_with("open");
        assert_eq!(
            sole_open_host(states, open, local).as_deref(),
            Some("studio")
        );
        // The same states with the local one open: no single host.
        assert_eq!(sole_open_host(states, |_| true, local), None);
        // Nothing open: none.
        assert_eq!(sole_open_host(states, |_| false, local), None);
    }

    #[test]
    fn each_harmless_o_option_is_parsed_and_passed_through() {
        for option in [
            "StrictHostKeyChecking=accept-new",
            "UserKnownHostsFile=/dev/null",
            "ServerAliveInterval=30",
            "ServerAliveCountMax=3",
            "Compression=yes",
            "IdentitiesOnly=yes",
            "AddKeysToAgent=yes",
            "Port=2222",
            "User=bob",
            "HostName=h.example",
        ] {
            let command = format!("ssh -t -o {option} studio 'claude attach a1'");
            let a = parse_ssh_attach(&command).unwrap_or_else(|| panic!("{option} must parse"));
            assert_eq!(target_options(&a.host), ["-o", option], "{option}");
            assert!(is_valid_host(&a.host), "{option}");
        }
    }

    #[test]
    fn unrelated_or_unsafe_commands_have_no_host_and_no_id() {
        for command in [
            "claude attach 4b8df0d3",
            "ssh studio.local ls -la",
            "ssh studio.local",
            "ssh -t studio.local 'tmux attach'",
            "ssh -t studio.local 'zsh -lc \"claude attach\"'",
            "ssh -t studio.local 'claude attach abc; rm -rf ~'",
            "ssh -t studio.local 'claude attach abc extra'",
            "ssh -t -oProxyCommand=x -J",
            "ssh -t -- -oProxyCommand=evil 'claude attach abc'",
            "ssh '$(evil)' 'claude attach abc'",
            "scp a studio:b",
            "",
        ] {
            assert_eq!(ssh(command), None, "{command}");
        }
    }

    #[test]
    fn references_round_trip_and_reject_unsafe_text() {
        let remote = qualify(Some("jclyons@studio.local"), "ab-1");
        assert_eq!(remote, "ssh:jclyons@studio.local:ab-1");
        assert_eq!(split_ref(&remote), (Some("jclyons@studio.local"), "ab-1"));
        assert_eq!(split_ref("ab-1"), (None, "ab-1"));
        assert!(is_valid_ref(&remote) && is_valid_ref("ab-1"));
        for bad in ["ssh:-oX=1:ab", "ssh:h:a;b", "ssh:h", "ssh::a", "a b", ""] {
            assert!(!is_valid_ref(bad), "{bad}");
        }
    }

    #[test]
    fn a_mixed_set_makes_one_group_per_host() {
        let refs: Vec<String> = [
            "l1",
            "ssh:studio:s1",
            "ssh:studio:s2",
            "l2",
            "ssh:other:o1",
            "ssh:studio:s1",
            "bad;id",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            group_by_host(&refs),
            [
                (None, vec!["l1".to_string(), "l2".to_string()]),
                (Some("other".to_string()), vec!["o1".to_string()]),
                (
                    Some("studio".to_string()),
                    vec!["s1".to_string(), "s2".to_string()]
                ),
            ]
        );
    }

    #[test]
    fn the_sole_host_needs_every_attach_on_one_host() {
        let local = |c: &str| c.starts_with("claude attach");
        let a = "ssh -t studio 'claude attach a1'";
        let b = "ssh studio 'claude attach b2'";
        let other = "ssh -t other 'claude attach c3'";
        assert_eq!(sole_host([a, b, "bash"], local), Some("studio".into()));
        assert_eq!(sole_host([a, other], local), None);
        assert_eq!(sole_host([a, "claude attach z9"], local), None);
        assert_eq!(sole_host(["bash"], local), None);
    }

    #[test]
    fn trees_from_two_hosts_merge_without_duplicates() {
        let one = r#"{"version":2,"stale":false,"workstreams":[{"id":"w1"},{"id":"w2"}],
            "unfiled":[{"ref":"o/r#1"}],"scope":{"resolved":{"a":["a","x"]}}}"#;
        let two = r#"{"version":2,"stale":true,"workstreams":[{"id":"w2"},{"id":"w3"}],
            "unfiled":[{"ref":"o/r#1"},{"ref":"o/r#2"}],"scope":{"resolved":{"b":["b"]}}}"#;
        let merged = merge_trees(&[one.into(), two.into()]).expect("merge");
        let tree = crate::model::Tree::parse(&merged).expect("parse");
        let ids: Vec<_> = tree.workstreams.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, ["w1", "w2", "w3"]);
        assert_eq!(tree.unfiled.len(), 2);
        assert!(tree.stale);
        let resolved = tree.scope.expect("scope").resolved;
        assert_eq!(resolved.len(), 2);
        assert!(merge_trees(&["nope".into()]).is_err());
        assert!(merge_trees(&[]).is_err());
    }
}
