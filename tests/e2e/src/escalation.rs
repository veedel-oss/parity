//! `ping` with sudo, with su and as root, and the errors of escalation, the
//! connection and the installed binary.

use std::thread;
use std::time::Duration;

use libtest_mimic::Failed;
use snapbox::str;

use crate::packages::{logins, refusals, sshd_option};
use crate::parity::Outcome;
use crate::reports::OUTSIDE;
use crate::vms::{Change, Vms};
use crate::{Access, Test};

pub(crate) const TESTS: &[(&str, Access, Test)] = &[
    ("ping_sudo", Access::Reads, ping_sudo),
    ("ping_su", Access::Reads, ping_su),
    (
        "ping_root_without_escalation",
        Access::Reads,
        ping_root_without_escalation,
    ),
    (
        "no_escalation_as_non_root",
        Access::Reads,
        no_escalation_as_non_root,
    ),
    ("wrong_password", Access::Reads, wrong_password),
    ("not_in_sudoers", Access::Reads, not_in_sudoers),
    ("wrong_su_password", Access::Reads, wrong_su_password),
    (
        "interrupt_at_the_su_prompt",
        Access::Reads,
        interrupt_at_the_su_prompt,
    ),
    (
        "no_terminal_no_prompt",
        Access::Alone,
        no_terminal_no_prompt,
    ),
    (
        "no_terminal_no_password_needed",
        Access::Alone,
        no_terminal_no_password_needed,
    ),
    ("binary_not_found", Access::Reads, binary_not_found),
    ("ssh_failure", Access::Reads, ssh_failure),
    ("option_like_target", Access::Reads, option_like_target),
    (
        "session_stays_open_at_the_end",
        Access::Together,
        session_stays_open_at_the_end,
    ),
    ("no_bye", Access::Together, no_bye),
    ("answer_too_many", Access::Alone, answer_too_many),
    ("first_error", Access::Alone, first_error),
    ("silent_at_once", Access::Together, silent_at_once),
    (
        "output_ends_without_the_session",
        Access::Together,
        output_ends_without_the_session,
    ),
    (
        "version_mismatch_before_password",
        Access::Alone,
        version_mismatch_before_password,
    ),
    (
        "binary_writable_by_others",
        Access::Alone,
        binary_writable_by_others,
    ),
    (
        "binary_owned_by_another_user",
        Access::Alone,
        binary_owned_by_another_user,
    ),
    ("acl_above_binary", Access::Alone, acl_above_binary),
    ("path_is_a_symlink", Access::Alone, path_is_a_symlink),
    (
        "another_binary_in_the_path",
        Access::Alone,
        another_binary_in_the_path,
    ),
    (
        "become_none_checks_the_binary",
        Access::Alone,
        become_none_checks_the_binary,
    ),
    ("no_further_session", Access::Alone, no_further_session),
    (
        "two_sessions_on_a_slow_target",
        Access::Alone,
        two_sessions_on_a_slow_target,
    ),
    (
        "one_check_of_the_binary",
        Access::Alone,
        one_check_of_the_binary,
    ),
    (
        "holder_refuses_write_acl",
        Access::Alone,
        holder_refuses_write_acl,
    ),
    (
        "holder_accepts_read_acl",
        Access::Alone,
        holder_accepts_read_acl,
    ),
    (
        "collect_mode_refuses_unsafe_binary",
        Access::Alone,
        collect_mode_refuses_unsafe_binary,
    ),
    (
        "attach_refuses_unsafe_binary",
        Access::Alone,
        attach_refuses_unsafe_binary,
    ),
];

fn ping_sudo(vms: &Vms) -> Result<(), Failed> {
    vms.parity("ping vm1")
        .password("testerpw")
        .run()?
        .exit(0)?
        .own_lines(str![[r#"
vm1: collect mode running, parity-collect VERSION (protocol 1.0)

"#]])?;
    Ok(())
}

fn ping_su(vms: &Vms) -> Result<(), Failed> {
    vms.parity("ping --become su vm1")
        .password("rootpw")
        .run()?
        .exit(0)?
        .own_lines(str![[r#"
vm1: collect mode running, parity-collect VERSION (protocol 1.0)

"#]])?;
    Ok(())
}

/// The user name of the target is not shown.
fn ping_root_without_escalation(vms: &Vms) -> Result<(), Failed> {
    vms.parity("ping --become none root@vm1")
        .run()?
        .exit(0)?
        .own_lines(str![[r#"
vm1: collect mode running, parity-collect VERSION (protocol 1.0)

"#]])?;
    Ok(())
}

fn no_escalation_as_non_root(vms: &Vms) -> Result<(), Failed> {
    vms.parity("ping --become none vm1").run()?.exit(2)?.own_lines(str![[r#"
[vm1] parity-collect: must run as root (effective UID 0); the parity CLI starts it with sudo or su
parity: collect mode on vm1 is not running as root; use --become sudo or --become su, or log in as root

"#]])?;
    Ok(())
}

fn wrong_password(vms: &Vms) -> Result<(), Failed> {
    vms.parity("ping vm1").password("wrong").run()?.exit(2)?.own_lines(str![[r#"
parity: privilege escalation with sudo on vm1 failed (exit status 1): wrong password, not allowed, or sudo not available; see the message above

"#]])?;
    Ok(())
}

fn not_in_sudoers(vms: &Vms) -> Result<(), Failed> {
    vms.parity("ping nosudo@vm1").password("nosudopw").run()?.exit(2)?.own_lines(str![[r#"
parity: privilege escalation with sudo on vm1 failed (exit status 1): wrong password, not allowed, or sudo not available; see the message above

"#]])?;
    Ok(())
}

fn wrong_su_password(vms: &Vms) -> Result<(), Failed> {
    vms.parity("ping --become su vm1").password("wrong").run()?.exit(2)?.own_lines(str![[r#"
parity: privilege escalation with su on vm1 failed (exit status 1): wrong password, not allowed, or su not available; see the message above

"#]])?;
    Ok(())
}

/// The run of COMMAND showed WANT password prompts on the terminal.
fn prompts(command: &str, out: &Outcome, want: usize) -> Result<(), Failed> {
    let prompt = regex::Regex::new(r"(?i)password[^:\n]*:")?;
    let asked = prompt.find_iter(&out.text).count();
    if asked != want {
        return Err(format!(
            "{asked} prompts with {command:?}, want {want}:\n{}",
            out.text
        )
        .into());
    }
    Ok(())
}

/// Ctrl-C at the prompt of su ends ssh with its own exit code: the CLI does not ask again.
fn interrupt_at_the_su_prompt(vms: &Vms) -> Result<(), Failed> {
    let command = "ping --become su vm1";
    let out = vms.parity(command).password("\u{3}").run()?;
    // The error follows the prompt on its line.
    out.exit(2)?
        .line_matching(r"parity: ssh to vm1 failed during privilege escalation \(exit status 255\); see ssh's message above$")?;
    prompts(command, &out, 1)
}

/// The sudo of vm1 also follows RULE until the guard is dropped.
fn sudoers_rule<'a>(vms: &'a Vms, rule: &str) -> Result<Change<'a>, Failed> {
    vms.change(
        "vm1",
        &format!("umask 227 && echo '{rule}' >/etc/sudoers.d/zz-e2e && visudo -c >/dev/null"),
        "rm -f /etc/sudoers.d/zz-e2e",
    )
}

/// Without a terminal on the target, nothing would hide a password while it is typed. So nothing asks for one, not even a sudo that is allowed
/// to (`visiblepw` in sudoers(5)).
fn no_terminal_no_prompt(vms: &Vms) -> Result<(), Failed> {
    let _sshd = sshd_option(vms, "PermitTTY no")?;
    let _sudo = sudoers_rule(vms, "Defaults visiblepw")?;
    for (escalation, error) in [
        (
            "sudo",
            "^parity: sudo on vm1 failed and cannot ask for a password, as vm1 allows no terminal for this login",
        ),
        (
            "su",
            "^parity: su needs a terminal to ask for the password, and vm1 allows none for this login",
        ),
    ] {
        let command = format!("ping --become {escalation} vm1");
        let out = vms
            .parity(&command)
            .password("rootpw")
            .timeout(Duration::from_secs(60))
            .run()?;
        prompts(&command, &out, 0)?;
        out.exit(2)?.line_matching(error)?;
    }
    Ok(())
}

/// A sudo that needs no password needs no terminal either.
fn no_terminal_no_password_needed(vms: &Vms) -> Result<(), Failed> {
    let _sshd = sshd_option(vms, "PermitTTY no")?;
    let _sudo = sudoers_rule(vms, "tester ALL = NOPASSWD: ALL")?;
    vms.parity("ping vm1").run()?.exit(0)?;
    Ok(())
}

fn binary_not_found(vms: &Vms) -> Result<(), Failed> {
    vms.parity("ping --parity-collect-path /opt/none/parity-collect vm1").run()?.exit(2)?.own_lines(str![[r#"
parity: parity-collect not found or not executable on vm1 as '/opt/none/parity-collect'; install the parity-collect package there, or point to it with --parity-collect-path

"#]])?;
    Ok(())
}

fn ssh_failure(vms: &Vms) -> Result<(), Failed> {
    vms.parity("ping --ssh-option Port=1 vm1")
        .run()?
        .exit(2)?
        .own_lines(str![[r#"
parity: ssh to vm1 failed (exit status 255); see ssh's message above

"#]])?;
    Ok(())
}

fn option_like_target(vms: &Vms) -> Result<(), Failed> {
    vms.parity("ping -- -oProxyCommand=x")
        .run()?
        .exit(2)?
        .own_lines(str![[r#"
parity: invalid target '-oProxyCommand=x': a target must not start with '-'

"#]])?;
    Ok(())
}

/// The CLI waits 30 seconds for ssh. All answers are there, so the run succeeds.
fn session_stays_open_at_the_end(vms: &Vms) -> Result<(), Failed> {
    let _stays = vms.change(
        "vm1",
        r#"printf '#!/bin/sh\n/usr/bin/parity-collect\nexec sleep 90\n' >/usr/local/bin/parity-collect-stays &&
            chmod 755 /usr/local/bin/parity-collect-stays"#,
        "rm -f /usr/local/bin/parity-collect-stays",
    )?;
    vms.parity(
        "ping --become none --parity-collect-path /usr/local/bin/parity-collect-stays root@vm1",
    )
    .run()?
    .exit(0)?
    .line("vm1 did not end the session within 30 seconds, so parity ended ssh")?
    .own_lines(str![[r#"
vm1: collect mode running, parity-collect VERSION (protocol 1.0)

"#]])?;
    Ok(())
}

/// /usr/local/bin/NAME, parity-collect without the answer that starts with the byte TAG (`Response` in crates/parity-proto): there it
/// runs the Python code THEN. A test that runs together with others needs a NAME of its own, of at most 15 bytes for `pkill -x`.
fn stops_before(name: &str, tag: u8, then: &str) -> String {
    format!(
        r#"cat >/usr/local/bin/{name} <<'EOF' && chmod 755 /usr/local/bin/{name}
#!/usr/bin/python3
import subprocess, sys, time
real = subprocess.Popen(["/usr/bin/parity-collect"], stdout=subprocess.PIPE).stdout
while True:
    size = real.read(4)
    answer = real.read(int.from_bytes(size, "big"))
    if answer[:1] == b"\x{tag:02x}":
        {then}
    sys.stdout.buffer.write(size + answer)
    sys.stdout.buffer.flush()
EOF"#
    )
}

fn no_stand_in(name: &str) -> String {
    format!("rm -f /usr/local/bin/{name}; pkill -x {name}; true")
}

/// All answers are there, so the report comes: 30 seconds after the CLI asked vm1 for the end, and although vm2 ends without a `Bye`.
fn no_bye(vms: &Vms) -> Result<(), Failed> {
    let undo = no_stand_in("stand-in-no-bye");
    let _silent = vms.change(
        "vm1",
        &stops_before("stand-in-no-bye", 2, "time.sleep(90)"),
        &undo,
    )?;
    let _ends = vms.change(
        "vm2",
        &stops_before("stand-in-no-bye", 2, "sys.exit()"),
        &undo,
    )?;
    let out = vms
        .parity(&format!(
            "compare targets --become none --check filesystem --parity-collect-path /usr/local/bin/stand-in-no-bye {OUTSIDE} --exclude /scenario root@vm1 root@vm2"
        ))
        .timeout(Duration::from_secs(120))
        .run()?;
    out.exit(0)?
        .line("vm1 did not end the session within 30 seconds, so parity ended ssh")?
        .line("parity-collect on vm2 ended with exit status 0; see the messages above; every answer was there before")?
        .line_matching("^Files below /: identical$")?;
    Ok(())
}

/// Contents carry no path. After one answer too many, they can belong to other files, so there is no report.
fn answer_too_many(vms: &Vms) -> Result<(), Failed> {
    // A `ChunkEnd`.
    let undo = no_stand_in("stand-in");
    let one_more = stops_before("stand-in", 2, r#"sys.stdout.buffer.write(b"\0\0\0\1\4")"#);
    let _vm1 = vms.change("vm1", &one_more, &undo)?;
    let _vm2 = vms.change("vm2", &one_more, &undo)?;
    let out = vms
        .parity(&format!(
            "compare targets --become none --check filesystem --parity-collect-path /usr/local/bin/stand-in {OUTSIDE} --exclude /scenario root@vm1 root@vm2"
        ))
        .run()?;
    out.exit(2)?.own_lines(str![[r#"
parity: unexpected answer from vm1 to the end request: ChunkEnd

"#]])?;
    Ok(())
}

/// The error of vm2 ends the run, although the walk of vm1 goes on.
fn first_error(vms: &Vms) -> Result<(), Failed> {
    let undo = no_stand_in("stand-in");
    let _slow = vms.change("vm1", &stops_before("stand-in", 5, "time.sleep(90)"), &undo)?;
    // A `ChunkEnd` in place of the first entries.
    let wrong = stops_before("stand-in", 5, r#"sys.stdout.buffer.write(b"\0\0\0\1\4")"#);
    let _wrong = vms.change("vm2", &wrong, &undo)?;
    let out = vms
        .parity("compare targets --become none --check filesystem --parity-collect-path /usr/local/bin/stand-in root@vm1 root@vm2")
        .timeout(Duration::from_secs(60))
        .run()?;
    out.exit(2)?.own_lines(str![[r#"
parity: unexpected answer from vm2: ChunkEnd

"#]])?;
    Ok(())
}

/// What a working target does at once has 30 seconds, here the answer to a ping and the hello after sudo.
fn silent_at_once(vms: &Vms) -> Result<(), Failed> {
    let undo = no_stand_in("stand-in-silent");
    let _stops = vms.change(
        "vm1",
        &stops_before("stand-in-silent", 1, "time.sleep(90)"),
        &undo,
    )?;
    let _silent = vms.change(
        "vm2",
        r#"cat >/usr/local/bin/stand-in-silent <<'EOF' && chmod 755 /usr/local/bin/stand-in-silent
#!/bin/sh
[ "$1" = hold ] || exit 0
echo "PARITY-HOLD 1 0 1.0.0 $$"
exec sleep 90
EOF"#,
        "rm -f /usr/local/bin/stand-in-silent",
    )?;
    let run = |args: &str| {
        vms.parity(&format!(
            "ping --parity-collect-path /usr/local/bin/stand-in-silent {args}"
        ))
        .password("testerpw")
        .timeout(Duration::from_secs(60))
        .run()
        .map_err(|e| format!("{args}: {}", e.message().unwrap_or_default()))
    };
    let (no_hello, no_pong) = thread::scope(|s| {
        let vm1 = s.spawn(|| run("--become none root@vm1"));
        (run("vm2"), vm1.join().expect("thread panicked"))
    });
    no_hello?.exit(2)?.own_lines(str![[r#"
parity: no answer from vm2 within 30 seconds: the connection is dead, or parity-collect hangs there or was killed

"#]])?;
    no_pong?.exit(2)?.own_lines(str![[r#"
parity: no answer from vm1 within 30 seconds: the connection is dead, or parity-collect hangs there or was killed

"#]])?;
    Ok(())
}

/// sshd passes the end on only when stderr is closed too.
fn output_ends_without_the_session(vms: &Vms) -> Result<(), Failed> {
    let _closes = vms.change(
        "vm1",
        r#"printf '#!/bin/sh\nexec >&- 2>&-\nexec sleep 90\n' >/usr/local/bin/parity-collect-closes &&
            chmod 755 /usr/local/bin/parity-collect-closes"#,
        "rm -f /usr/local/bin/parity-collect-closes",
    )?;
    vms.parity(
        "ping --become none --parity-collect-path /usr/local/bin/parity-collect-closes root@vm1",
    )
    .run()?
    .exit(2)?
    .own_lines(str![[r#"
parity: parity-collect on vm1 closed its output, but did not end

"#]])?;
    Ok(())
}

/// Refused before the password prompt. The stand-in prints a hold line of
/// protocol 0.9, older than the CLI's (docs/collect-mode.md, Attaching).
fn version_mismatch_before_password(vms: &Vms) -> Result<(), Failed> {
    let _old = vms.change(
        "vm1",
        r#"printf '#!/bin/sh\necho "PARITY-HOLD 0 9 0.9.0 $$"\n' >/usr/local/bin/parity-collect-old &&
            chmod 755 /usr/local/bin/parity-collect-old"#,
        "rm -f /usr/local/bin/parity-collect-old",
    )?;
    vms.parity("ping --parity-collect-path /usr/local/bin/parity-collect-old vm1").run()?.exit(2)?.own_lines(str![[r#"
parity: parity-collect 0.9.0 on vm1 speaks protocol 0.9, but parity VERSION needs protocol 1.0 or a later 1.x; install or upgrade the parity-collect package on vm1

"#]])?;
    Ok(())
}

// Through the CLI, its own check in the target's shell refuses first: docs/collect-mode.md, The binary run as root. The tests that start
// parity-collect without the CLI cover the collector's own check.

// A directory above the binary that everyone can write to.
const OPEN_DIR: (&str, &str) = (
    "mkdir -m 777 /opt/open && cp /usr/bin/parity-collect /opt/open/",
    "rm -rf /opt/open",
);

fn binary_writable_by_others(vms: &Vms) -> Result<(), Failed> {
    let _open = vms.change("vm1", OPEN_DIR.0, OPEN_DIR.1)?;
    vms.parity("ping --parity-collect-path /opt/open/parity-collect vm1")
        .run()?
        .exit(2)?
        .own_lines(str![[r#"
[vm1] parity: refusing to run /opt/open/parity-collect as root: /opt/open can be changed by other users: it is writable by others (mode 0777)
parity: parity-collect on vm1 is not safe to run as root; see the messages above

"#]])?;
    Ok(())
}

fn binary_owned_by_another_user(vms: &Vms) -> Result<(), Failed> {
    let _foreign = vms.change(
        "vm1",
        "mkdir -m 755 /opt/open && cp /usr/bin/parity-collect /opt/open/ && chown 1001 /opt/open/parity-collect",
        "rm -rf /opt/open",
    )?;
    vms.parity("ping --parity-collect-path /opt/open/parity-collect vm1")
        .run()?
        .exit(2)?
        .own_lines(str![[r#"
[vm1] parity: refusing to run /opt/open/parity-collect as root: /opt/open/parity-collect can be changed by other users: it does not belong to root
parity: parity-collect on vm1 is not safe to run as root; see the messages above

"#]])?;
    Ok(())
}

/// The target's shell shows only that an ACL exists, so the CLI refuses any, also one that only lets read.
fn acl_above_binary(vms: &Vms) -> Result<(), Failed> {
    let _acl = vms.change("vm1", &acl_dir(5), "rm -rf /opt/acl")?;
    vms.parity("ping --parity-collect-path /opt/acl/parity-collect vm1")
        .run()?
        .exit(2)?
        .own_lines(str![[r#"
[vm1] parity: refusing to run /opt/acl/parity-collect as root: /opt/acl has an ACL, which parity cannot check on the target
parity: parity-collect on vm1 is not safe to run as root; see the messages above

"#]])?;
    Ok(())
}

/// Root runs the path of the user, and a symlink could lead elsewhere after the check: refused before the password prompt.
fn path_is_a_symlink(vms: &Vms) -> Result<(), Failed> {
    let _link = vms.change(
        "vm1",
        "ln -s /usr/bin/parity-collect /usr/local/bin/parity-collect-link",
        "rm -f /usr/local/bin/parity-collect-link",
    )?;
    let command = "ping --parity-collect-path /usr/local/bin/parity-collect-link vm1";
    let out = vms.parity(command).password("testerpw").run()?;
    prompts(command, &out, 0)?;
    out.exit(2)?.own_lines(str![[r#"
[vm1] parity: refusing to run /usr/local/bin/parity-collect-link as root: its real path is /usr/bin/parity-collect, use that
parity: parity-collect on vm1 is not safe to run as root; see the messages above

"#]])?;
    Ok(())
}

/// The PATH of the target does not choose the binary.
fn another_binary_in_the_path(vms: &Vms) -> Result<(), Failed> {
    let _other = vms.change(
        "vm1",
        r#"printf '#!/bin/sh\necho "the wrong one"\n' >/usr/local/bin/parity-collect && chmod 755 /usr/local/bin/parity-collect"#,
        "rm -f /usr/local/bin/parity-collect",
    )?;
    vms.parity("ping vm1")
        .password("testerpw")
        .run()?
        .exit(0)?
        .line_matching("^vm1: collect mode running")?;
    Ok(())
}

/// A target that allows one session for each connection: an error with sudo and su, no second try and no second login. Without escalation, the
/// files need one session.
fn no_further_session(vms: &Vms) -> Result<(), Failed> {
    let _sshd = sshd_option(vms, "MaxSessions 1")?;
    for (escalation, password) in [("sudo", "testerpw"), ("su", "rootpw")] {
        let before = logins(vms, "tester")?;
        let out = vms
            .parity(&format!("ping --become {escalation} vm1"))
            .password(password)
            .run()?;
        refusals(&out, 1)?;
        out.exit(2)?.own_lines(str![[r#"
parity: ssh to vm1 failed during privilege escalation (exit status 255); see ssh's message above

"#]])?;
        let new = logins(vms, "tester")? - before;
        if new != 1 {
            return Err(format!("{new} logins on vm1 with {escalation}, want 1").into());
        }
    }
    vms.parity(&format!(
        "compare targets --become none --check filesystem {OUTSIDE} root@vm1 root@vm1"
    ))
    .run()?
    .exit(0)?;
    Ok(())
}

/// A `sudo` that first slows down the sshd of its session: sshd gets the CPU only when nothing else wants it, and loops want it for 3 seconds.
/// What undoes it.
const SLOW_SSHD: (&str, &str) = (
    r#"cat >/usr/local/bin/sudo <<'EOF' && chmod 755 /usr/local/bin/sudo
#!/bin/sh
sshd=$PPID
until case $(ps -o comm= -p "$sshd") in sshd*) true ;; *) false ;; esac || [ "${sshd:-1}" -le 1 ]; do
    sshd=$(ps -o ppid= -p "$sshd" | tr -d ' ')
done
chrt -i -p 0 "$sshd"
for _ in $(seq "$(nproc)"); do
    setsid timeout 3 sh -c 'while :; do :; done' </dev/null >/dev/null 2>&1 &
done
exec /usr/bin/sudo "$@"
EOF"#,
    "rm -f /usr/local/bin/sudo; pkill -u tester -x timeout; true",
);

/// sshd frees the slot of a session a moment after the session has ended. So a slow target that allows two sessions for each connection can
/// refuse the session for the packages, which follows the one of sudo at once. The CLI opens it once more: the run works, with one login on
/// vm1. Whether sshd refuses it depends on the timing; `packages::no_further_session` counts the tries.
fn two_sessions_on_a_slow_target(vms: &Vms) -> Result<(), Failed> {
    let _sshd = sshd_option(vms, "MaxSessions 2")?;
    // A prompt would take longer than the loops.
    let _sudo = sudoers_rule(vms, "tester ALL = NOPASSWD: ALL")?;
    let _slow = vms.change("vm1", SLOW_SSHD.0, SLOW_SSHD.1)?;
    let before = logins(vms, "tester")?;
    // vm1 last: its session for the packages then follows the one of sudo without the login of vm2 between them. Not the scenario, with its
    // sensitive file.
    let command = format!("compare targets {OUTSIDE} --exclude /scenario vm2 vm1");
    let out = vms.parity(&command).password("testerpw").run()?;
    out.line_matching("^Result: (identical|differences found)$")?;
    // The packages of the scenario can differ.
    if !(0..=1).contains(&out.code) {
        return Err(format!("exit {}, want 0 or 1", out.code).into());
    }
    let new = logins(vms, "tester")? - before;
    if new != 1 {
        return Err(format!("{new} logins on vm1, want 1").into());
    }
    Ok(())
}

/// The CLI checks the binary before the holder starts, and not again before sudo. Only this check runs `stat`.
fn one_check_of_the_binary(vms: &Vms) -> Result<(), Failed> {
    let _stat = vms.change(
        "vm1",
        r#"cat >/usr/local/bin/stat <<'EOF' && chmod 755 /usr/local/bin/stat
#!/bin/sh
if pgrep -u tester -x parity-collect >/dev/null; then echo again; else echo first; fi >>/tmp/checks
exec /usr/bin/stat "$@"
EOF"#,
        "rm -f /usr/local/bin/stat /tmp/checks",
    )?;
    vms.parity("ping vm1").password("testerpw").run()?.exit(0)?;
    same(
        "the checks",
        &vms.root("vm1", "sort -u /tmp/checks")?,
        "first\n",
    )
}

/// With --become none no holder runs, and the CLI checks the binary all the same.
fn become_none_checks_the_binary(vms: &Vms) -> Result<(), Failed> {
    let _open = vms.change("vm1", OPEN_DIR.0, OPEN_DIR.1)?;
    vms.parity("ping --become none --parity-collect-path /opt/open/parity-collect root@vm1")
        .run()?
        .exit(2)?
        .own_lines(str![[r#"
[vm1] parity: refusing to run /opt/open/parity-collect as root: /opt/open can be changed by other users: it is writable by others (mode 0777)
parity: parity-collect on vm1 is not safe to run as root; see the messages above

"#]])?;
    Ok(())
}

/// Makes /opt/acl with a copy of the binary and an access ACL that gives nosudo PERM, an octal digit. The VMs have no setfacl, so
/// python3 writes the ACL in the kernel's xattr format (`linux/posix_acl_xattr.h`), which the kernel checks; it sets the group bits of
/// the mode to the ACL's mask.
fn acl_dir(perm: u8) -> String {
    let entries =
        format!("[(1, 7, n), (2, {perm}, u), (4, 5, n), (16, {perm} | 5, n), (32, 5, n)]");
    format!(
        "mkdir -m 755 /opt/acl && cp /usr/bin/parity-collect /opt/acl/ && python3 -c 'import os, pwd, struct; \
         u = pwd.getpwnam(\"nosudo\").pw_uid; n = 0xffffffff; os.setxattr(\"/opt/acl\", \"system.posix_acl_access\", \
         struct.pack(\"<I\", 2) + b\"\".join(struct.pack(\"<HHI\", *e) for e in {entries}))'"
    )
}

// The holder as the CLI starts it, without the CLI; it ends when its input does.
const HOLD: &str = r#": | /opt/acl/parity-collect hold 0123456789abcdef 2>&1; echo "exit $?""#;

/// A real ACL, which the unit tests of the holder only imitate. Its mask makes the mode 0775, and a directory may be writable by its
/// group, so only the ACL refuses.
fn holder_refuses_write_acl(vms: &Vms) -> Result<(), Failed> {
    let _acl = vms.change("vm1", &acl_dir(7), "rm -rf /opt/acl")?;
    let out = vms.ssh("vm1", HOLD)?;
    same(
        "parity-collect hold",
        &out,
        "parity-collect hold: refusing to run /opt/acl/parity-collect as root: /opt/acl can be changed by other users: \
         its ACL gives a named user or group write access\nexit 3\n",
    )
}

fn holder_accepts_read_acl(vms: &Vms) -> Result<(), Failed> {
    let _acl = vms.change("vm1", &acl_dir(5), "rm -rf /opt/acl")?;
    let out = vms.ssh("vm1", HOLD)?;
    if !(out.starts_with("PARITY-HOLD ") && out.ends_with("\nexit 0\n")) {
        return Err(format!("parity-collect hold: {out:?}, want its hold line and exit 0").into());
    }
    Ok(())
}

/// With --become none, a key with a forced command or a sudoers rule for attach no holder runs: collect mode and attach check their
/// binary themselves, before they read anything.
fn collect_mode_refuses_unsafe_binary(vms: &Vms) -> Result<(), Failed> {
    let _open = vms.change("vm1", OPEN_DIR.0, OPEN_DIR.1)?;
    let out = vms.root(
        "vm1",
        r#"/opt/open/parity-collect </dev/null 2>&1; echo "exit $?""#,
    )?;
    same("parity-collect", &out, &format!("{OPEN_REFUSED}\nexit 3\n"))
}

fn attach_refuses_unsafe_binary(vms: &Vms) -> Result<(), Failed> {
    let _open = vms.change("vm1", OPEN_DIR.0, OPEN_DIR.1)?;
    let out = vms.root(
        "vm1",
        r#"/opt/open/parity-collect attach 2 0123456789abcdef 2>&1; echo "exit $?""#,
    )?;
    same(
        "parity-collect attach",
        &out,
        &format!("{OPEN_REFUSED}\nexit 3\n"),
    )
}

const OPEN_REFUSED: &str = "parity-collect: refusing to run /opt/open/parity-collect as root: /opt/open can be changed by other users: \
                            it is writable by others (mode 0777)";

fn same(what: &str, out: &str, want: &str) -> Result<(), Failed> {
    if out == want {
        return Ok(());
    }
    Err(format!("{what}: {out:?}, want {want:?}").into())
}
