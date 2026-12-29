//! The sandbox of macOS: `sandbox-exec` with a profile that is written for each command (docs/design/sandbox.md,
//! section 9). It allows by default and then denies; the last rule that fits wins, as in rules.rs.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use super::groups::{Group, Keys};
use super::rules::{Rule, needed};

pub const PROGRAM: &str = "/usr/bin/sandbox-exec";

/// What the profile is made from
pub struct Profile<'a> {
    pub rules: &'a [Rule],
    /// Folders in which Unix sockets are open
    pub sockets: &'a [PathBuf],
    /// And where they are closed all the same
    pub no_sockets: &'a [PathBuf],
    /// But for this one
    pub own_agent: Option<&'a Path>,
    pub keys: &'a [Keys],
    /// Folders that must stay where they are: something else in their place would be opened by the next start
    pub pinned: &'a [PathBuf],
    pub groups: &'a [Group],
    /// Folders that may be made
    pub above: &'a [PathBuf],
}

/// Services of the system that do things for others, outside the sandbox. `launchservicesd` and `lsd.mapdb` aren't here:
/// browsers abort without them, and with them nothing can be started or ended, only seen which apps run
const SERVICES: &[(Option<Group>, &[&str])] = &[
    (
        Some(Group::Keychain),
        &[
            "com.apple.SecurityServer",
            "com.apple.securityd",
            "com.apple.securityd.xpc",
        ],
    ),
    (
        Some(Group::Clipboard),
        &["com.apple.pasteboard.1", "com.apple.pasteboard.pasted"],
    ),
    (
        Some(Group::Apps),
        &[
            "com.apple.coreservices.appleevents",
            "com.apple.lsd.modifydb",
            "com.apple.lsd.open",
            "com.apple.windowserver",
            "com.apple.windowserver.active",
            "com.apple.windowmanager.server",
            "com.apple.notificationcenterui.main",
            "com.apple.usernotifications.listener",
            "com.apple.usernotifications.usernotificationservice",
            "com.apple.shortcuts.xpc",
            "com.apple.siri.shortcuts",
            "com.apple.replayd",
        ],
    ),
    // What can put a window of the system in front of the user: for a password, a permission, an installation.
    // Whoever answers it doesn't see that a command of the model asks
    (
        None,
        &[
            "com.apple.CoreAuthentication.agent",
            "com.apple.UNCUserNotification",
            "com.apple.authd",
            "com.apple.backgroundtaskmanagementagent",
            "com.apple.dt.CommandLineTools.installondemand",
            "com.apple.installd",
            "com.apple.security.agent",
            "com.apple.security.authhost",
            "com.apple.taskgated",
            "com.apple.tccd",
            "com.apple.tccd.system",
            "com.apple.xpc.smd",
        ],
    ),
];

fn quoted(path: &Path) -> String {
    let mut out = String::from("\"");
    for c in path.to_string_lossy().chars() {
        if matches!(c, '"' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

fn all(kind: &str, paths: &[PathBuf]) -> String {
    let one = |path: &PathBuf| format!(" ({kind} {})", quoted(path));
    paths.iter().map(one).collect()
}

impl Profile<'_> {
    pub fn text(&self) -> String {
        let has = |group: Group| self.groups.contains(&group);
        let mut out = String::from("(version 1)\n(allow default)\n(deny file-write*)\n");
        for (write, operations) in [
            (false, "file-read-data file-read-xattr"),
            (true, "file-write*"),
        ] {
            for (open, path) in needed(self.rules, write, |path| path.symlink_metadata().is_ok()) {
                let word = if open { "allow" } else { "deny" };
                let _ = writeln!(out, "({word} {operations} (subpath {}))", quoted(path));
            }
        }
        for keys in self.keys.iter().filter(|keys| !keys.paths.is_empty()) {
            for program in &keys.programs {
                let paths = all("subpath", &keys.paths);
                let program = quoted(program);
                let _ = writeln!(
                    out,
                    "(allow file-read-data (require-all (require-any{paths}) (process-path {program})))"
                );
            }
        }
        // Only a folder: a link in its place would lead elsewhere
        if !self.above.is_empty() {
            let _ = writeln!(
                out,
                "(allow file-write-create (require-all (vnode-type DIRECTORY) (require-any{})))",
                all("literal", self.above)
            );
        }
        if !self.pinned.is_empty() {
            let _ = writeln!(
                out,
                "(deny file-write-unlink{})",
                all("literal", self.pinned)
            );
        }

        // A terminal of its own is fine. The user's are not: what is typed into one runs outside
        out.push_str(
            "(allow file-read* file-write* file-ioctl (regex #\"^/dev/(null|zero|random|urandom|dtracehelper|ptmx|fd/)\") (literal \"/dev/ptmx\"))\n\
             (deny file-read-data file-write* file-ioctl (literal \"/dev/tty\") (regex #\"^/dev/ttys\"))\n\
             (allow pseudo-tty)\n\
             (allow file-read* file-write* file-ioctl (require-all (regex #\"^/dev/ttys\") (extension \"com.apple.sandbox.pty\")))\n",
        );

        out.push_str(
            "(deny network-outbound (remote unix-socket))\n\
             (allow network-outbound (literal \"/private/var/run/mDNSResponder\") (literal \"/private/var/run/syslog\"))\n",
        );
        for (word, dirs) in [("allow", self.sockets), ("deny", self.no_sockets)] {
            if !dirs.is_empty() {
                let dirs = all("subpath", dirs);
                let _ = writeln!(out, "({word} network-outbound{dirs})");
            }
        }
        if let Some(agent) = self.own_agent {
            let agent = quoted(agent);
            let _ = writeln!(out, "(allow network-outbound (literal {agent}))");
        }

        for (group, names) in SERVICES {
            if !group.is_some_and(has) {
                for name in *names {
                    let _ = writeln!(out, "(deny mach-lookup (global-name \"{name}\"))");
                }
            }
        }
        // Spotlight knows what is in the files, and the preferences are written by another process
        out.push_str(
            "(deny mach-lookup (global-name-regex #\"^com\\.apple\\.metadata\\.\"))\n\
             (deny user-preference-read user-preference-write)\n",
        );
        if !has(Group::Apps) {
            out.push_str("(deny appleevent-send)\n(deny lsopen)\n");
        }
        // Taking hold of another process makes the kernel ask a service of the system, which opens a window for a password
        // and starts no other program until it is answered. The debuggers are named as well, should the rule before miss
        out.push_str(
            "(deny job-creation)\n\
             (deny authorization-right-obtain)\n\
             (deny mach-priv-task-port)\n\
             (deny process-exec* (regex #\"/(debugserver|lldb|dtrace)$\"))\n\
             (deny signal)\n(allow signal (target self))\n(allow signal (target same-sandbox))\n\
             (deny process-info* (target others))\n(allow process-info* (target same-sandbox))\n",
        );
        out
    }
}

/// In another sandbox, macOS takes a profile only if it says the same as the one outside. So the trial has a rule that no
/// other sandbox has. Without one it would work in `(allow default)`, and then every command fails
const TRIAL: &str =
    "(version 1)(allow default)(deny file-write* (literal \"/private/var/empty/capy-trial\"))";

/// Whether a sandbox can be started here, tried once. The error is why not
pub fn works() -> Result<(), Broken> {
    static WORKS: OnceLock<Result<(), Broken>> = OnceLock::new();
    *WORKS.get_or_init(|| {
        let mut command = Command::new(PROGRAM);
        command.args(["-p", TRIAL, "/usr/bin/true"]);
        match crate::start::output(&mut command) {
            Ok(output) if output.status.success() => Ok(()),
            Ok(output) => {
                let error = String::from_utf8_lossy(&output.stderr);
                tracing::warn!("no sandbox: {}", error.trim());
                Err(match is_inside(&error) {
                    true => Broken::Inside,
                    false => Broken::Failed,
                })
            }
            Err(e) => {
                tracing::warn!("no sandbox: {PROGRAM}: {e}");
                Err(Broken::Failed)
            }
        }
    })
}

/// What sandbox-exec says when this process is in a sandbox already
pub fn is_inside(error: &str) -> bool {
    error.contains("sandbox_apply: Operation not permitted")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Broken {
    /// capy itself runs in one
    Inside,
    Failed,
}
