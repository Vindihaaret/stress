//! Updates from GitHub, like Vifte: an automatic check every day, week or
//! month (the user's choice, can be turned off), optionally one each time
//! Stress starts, and a manual one. A new release is downloaded as source, built
//! with its own install.sh and installed into ~/.local – no root needed.
//!
//! The check uses GitHub's public API through `curl`; nothing about the user
//! is sent.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::{gio, glib};
use serde_json::Value;

use super::{App, CURRENT};
use crate::config::{Config, Notified, UPDATE_INTERVALS};
use crate::i18n::{tr, trf};

const REPO: &str = "Vindihaaret/stress";
/// The check at start waits a little, so the window is up and the network too.
const START_CHECK_DELAY: Duration = Duration::from_secs(10);
/// The network may not be up right after login.
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(60);
/// How often Stress looks whether an automatic check is due.
const RECHECK_EVERY: Duration = Duration::from_secs(3600);
/// A failed automatic check is tried again after these many seconds (the
/// network is often not up yet at login), then not before the next due check.
const RETRY_AFTER: [u64; 3] = [120, 600, 1800];
/// How long "Later" holds when the regular automatic check is turned off.
const REMIND_DAYS_WHEN_OFF: u32 = 7;

/// Downloads a release and installs it with its install.sh. On x86_64 that is
/// the ready-made program the release workflow attaches, checked against its
/// checksum; elsewhere, or for a release without one, the source code is built
/// and the source and build files are deleted again afterwards.
/// Arguments: $1 = tag (e.g. v0.3.0), $2 = version (e.g. 0.3.0).
const INSTALL_SCRIPT: &str = r#"set -eu
dir="$(mktemp -d "${TMPDIR:-/tmp}/stresstest-update-XXXXXX")"
# The build files (about 1 GB) are only needed while building, so they go too.
build="${XDG_CACHE_HOME:-$HOME/.cache}/stresstest/build"
trap 'rm -rf "$dir" "$build"; rmdir "${build%/build}" 2>/dev/null || true' EXIT
package="stresstest-$(uname -m)-linux.tar.gz"
base="https://github.com/Vindihaaret/stress/releases/download/$1"
echo "Downloading $1 …"
if curl -fsL --max-time 300 "$base/$package" -o "$dir/package.tar.gz"; then
    curl -fsSL --max-time 60 "$base/$package.sha256" -o "$dir/package.sha256"
    expected="$(cut -d' ' -f1 "$dir/package.sha256")"
    actual="$(sha256sum "$dir/package.tar.gz" | cut -d' ' -f1)"
    if [ "$expected" != "$actual" ]; then
        echo "The download is damaged (wrong checksum)." >&2
        exit 1
    fi
    tar -xzf "$dir/package.tar.gz" -C "$dir" --no-same-owner
    if [ "$(cat "$dir/stresstest/VERSION" 2>/dev/null)" != "$2" ]; then
        echo "The download is not Stress $2." >&2
        exit 1
    fi
    sh "$dir/stresstest/install.sh"
    exit 0
fi
echo "No ready-made program for this computer; building from source …"
curl -fsSL --max-time 300 "https://github.com/Vindihaaret/stress/archive/refs/tags/$1.tar.gz" -o "$dir/source.tar.gz"
tar -xzf "$dir/source.tar.gz" -C "$dir" --no-same-owner
src="$(find "$dir" -mindepth 1 -maxdepth 1 -type d | head -n 1)"
if [ ! -f "$src/install.sh" ] || ! grep -q "^version = \"$2\"$" "$src/Cargo.toml"; then
    echo "The download is not Stress $2." >&2
    exit 1
fi
export CARGO_TARGET_DIR="$build"
export PATH="$HOME/.cargo/bin:$PATH"
sh "$src/install.sh"
echo "Removing build files …"
"#;

#[derive(Clone)]
pub struct Release {
    tag: String,
    version: String,
    notes: String,
    url: String,
}

thread_local! {
    /// The newest release found, for the notification's "show" action.
    static LATEST: RefCell<Option<Release>> = const { RefCell::new(None) };
    static CHECKING: Cell<bool> = const { Cell::new(false) };
    /// Automatic checks that failed in a row.
    static FAILURES: Cell<u32> = const { Cell::new(0) };
    /// The settings behind the automatic check that is running or waiting.
    static WANTED: Cell<Wanted> = const { Cell::new(Wanted { at_start: false, regular: false }) };
    /// The one retry that is waiting, if any.
    static RETRY: RefCell<Option<glib::SourceId>> = const { RefCell::new(None) };
}

/// Which settings asked for an automatic check.
#[derive(Clone, Copy, Default)]
struct Wanted {
    at_start: bool,
    regular: bool,
}

impl Wanted {
    fn and(self, other: Wanted) -> Wanted {
        Wanted { at_start: self.at_start || other.at_start, regular: self.regular || other.regular }
    }

    /// Whether a setting that asked for the check is still on.
    fn still_on(self, config: &Config) -> bool {
        self.at_start && config.check_on_start || self.regular && config.auto_update_check
    }
}

/// Whether the regular check is due: the interval has passed since the last
/// check, or a "Later" has run out and nothing has been checked since then.
fn check_due(config: &Config, now: i64) -> bool {
    if !config.auto_update_check {
        return false;
    }
    let interval = i64::from(config.update_interval_days) * 86_400;
    let reminder_due = config.update_notified.as_ref().is_some_and(|n| {
        let remind_at = n.at.saturating_add(interval);
        n.at > 0 && now >= remind_at && config.last_update_check < remind_at
    });
    reminder_due || now - config.last_update_check >= interval
}

fn unix_now() -> i64 {
    glib::DateTime::now_utc().map(|now| now.to_unix()).unwrap_or(0)
}

fn cancel_retry() {
    if let Some(waiting) = RETRY.with(|r| r.borrow_mut().take()) {
        waiting.remove();
    }
}

/// Sets the timer for the next automatic attempt, in place of any other.
fn schedule_retry(seconds: u64) {
    cancel_retry();
    let timer = glib::timeout_add_local_once(Duration::from_secs(seconds), || {
        RETRY.with(|r| r.borrow_mut().take());
        let Some(app) = CURRENT.with(|c| c.borrow().upgrade()) else { return };
        // The user may have turned the checks off while this waited.
        if WANTED.with(Cell::get).still_on(&app.config.borrow()) {
            app.check_automatically(Wanted::default());
        } else {
            dlog!("Update check: no retry, the setting is now off");
            WANTED.with(Cell::take);
            FAILURES.with(|f| f.set(0));
        }
    });
    RETRY.with(|r| *r.borrow_mut() = Some(timer));
}

/// The seconds to wait before trying again after `failures` automatic checks
/// in a row have failed, or `None` when it is time to give up.
fn retry_delay(failures: u32) -> Option<u64> {
    let index = usize::try_from(failures.checked_sub(1)?).ok()?;
    RETRY_AFTER.get(index).copied()
}

/// Whether an automatic check should tell the user about `tag`: always for a
/// release not shown before, otherwise once `days` have passed since then. A
/// missing or impossible time counts as never shown.
fn should_remind(tag: &str, notified: Option<&Notified>, now: i64, days: u32) -> bool {
    match notified {
        Some(n) if n.tag == tag && n.at > 0 && n.at <= now => now - n.at >= i64::from(days) * 86_400,
        _ => true,
    }
}

/// What a check found.
enum Found {
    Failed,
    Newest { tag: String, newer: bool },
}

#[derive(Debug, PartialEq)]
enum Action {
    Nothing,
    ShowError,
    UpToDate,
    RetryIn(u64),
    Offer,
}

/// Decides what to do after a check, without any window: counts failures,
/// stamps the check and records what the user is told about in `config`.
/// The caller saves the config and carries out the action.
fn after_check(found: Found, manual: bool, failures: &mut u32, config: &mut Config, now: i64) -> Action {
    let (tag, newer) = match found {
        Found::Failed if manual => return Action::ShowError,
        Found::Failed => {
            *failures += 1;
            return retry_delay(*failures).map_or(Action::Nothing, Action::RetryIn);
        }
        Found::Newest { tag, newer } => (tag, newer),
    };
    *failures = 0;
    config.last_update_check = now;
    if !newer {
        return if manual { Action::UpToDate } else { Action::Nothing };
    }
    if !manual {
        if config.skipped_version.as_deref() == Some(tag.as_str()) {
            return Action::Nothing;
        }
        let days = if config.auto_update_check { config.update_interval_days } else { REMIND_DAYS_WHEN_OFF };
        if !should_remind(&tag, config.update_notified.as_ref(), now, days) {
            return Action::Nothing;
        }
    }
    config.update_notified = Some(Notified { tag, at: now });
    Action::Offer
}

fn parse_version(text: &str) -> Option<(u32, u32, u32)> {
    let mut parts = text.trim().trim_start_matches('v').split('.');
    let mut next = || -> Option<u32> {
        match parts.next() {
            Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => p.parse().ok(),
            Some(_) => None,
            None => Some(0),
        }
    };
    let version = (next()?, next()?, next()?);
    parts.next().is_none().then_some(version)
}

fn is_newer(tag: &str) -> bool {
    match (parse_version(tag), parse_version(env!("CARGO_PKG_VERSION"))) {
        (Some(new), Some(current)) => new > current,
        _ => false,
    }
}

/// Updating from the app only applies to the copy install.sh put in ~/.local,
/// not to `cargo run` in a source tree.
fn is_installed() -> bool {
    let installed = glib::home_dir().join(".local/bin/stresstest").canonicalize().ok();
    let running = std::env::current_exe().ok().and_then(|p| p.canonicalize().ok());
    installed.is_some() && installed == running
}

fn release_info(json: &str) -> Result<Release, String> {
    let data: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let tag = data["tag_name"].as_str().unwrap_or_default().to_owned();
    let Some((a, b, c)) = parse_version(&tag) else {
        return Err(format!("unexpected release “{tag}”"));
    };
    if data["draft"] == true || data["prerelease"] == true {
        return Err(format!("unexpected release “{tag}”"));
    }
    Ok(Release {
        version: format!("{a}.{b}.{c}"),
        notes: plain_notes(data["body"].as_str().unwrap_or_default()),
        url: data["html_url"].as_str().map(str::to_owned).unwrap_or_else(|| format!("https://github.com/{REPO}/releases")),
        tag,
    })
}

/// Release notes are Markdown; show them as readable plain text.
fn plain_notes(markdown: &str) -> String {
    let mut lines = Vec::new();
    for line in markdown.lines() {
        if line.trim_start().starts_with("```") {
            continue;
        }
        let line = line.trim_start_matches('#').trim_start();
        let line = line.replace("**", "").replace('`', "");
        let line = match line.trim_start().strip_prefix("- ").or_else(|| line.trim_start().strip_prefix("* ")) {
            Some(rest) => format!("• {rest}"),
            None => line,
        };
        lines.push(line);
    }
    let text = lines.join("\n").trim().to_owned();
    match text.char_indices().nth(900) {
        Some((cut, _)) => format!("{}\n…", text[..cut].rsplit_once('\n').map_or(&text[..cut], |(head, _)| head)),
        None => text,
    }
}

fn fetch_latest(done: impl FnOnce(Result<Release, String>) + 'static) {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let agent = format!("stresstest/{}", env!("CARGO_PKG_VERSION"));
    let argv = ["curl", "-fsSL", "--max-time", "15", "-H", "Accept: application/vnd.github+json", "-A", &agent, &url];
    let argv: Vec<&std::ffi::OsStr> = argv.iter().map(|a| a.as_ref()).collect();
    let flags = gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE;
    let process = match gio::Subprocess::newv(&argv, flags) {
        Ok(process) => process,
        Err(err) => return done(Err(err.to_string())),
    };
    let child = process.clone();
    process.communicate_utf8_async(None, None::<&gio::Cancellable>, move |result| {
        done(match result {
            Ok((Some(out), _)) if child.is_successful() => release_info(&out),
            Ok((_, err)) => Err(err.map(|e| e.trim().to_owned()).filter(|e| !e.is_empty()).unwrap_or_else(|| "no answer from GitHub".into())),
            Err(err) => Err(err.to_string()),
        });
    });
}

/// Starts the check at start (when chosen), the regular background check and
/// the notification action.
pub fn start_auto_checks(application: &adw::Application) {
    let show = gio::ActionEntry::builder("show-update")
        .activate(|_: &adw::Application, _, _| {
            let release = LATEST.with(|latest| latest.borrow().clone());
            let Some(app) = CURRENT.with(|c| c.borrow().upgrade()) else { return };
            app.window.present();
            match release {
                Some(release) => app.show_update_dialog(release),
                // The notification is from before Stress was restarted.
                None => app.check_for_updates(true),
            }
        })
        .build();
    application.add_action_entries([show]);

    // Screenshot and test runs stay off the network.
    if std::env::var_os("STRESS_SCREENSHOT").is_some() {
        return;
    }
    glib::timeout_add_local_once(START_CHECK_DELAY, || {
        if let Some(app) = CURRENT.with(|c| c.borrow().upgrade()) {
            if app.config.borrow().check_on_start {
                dlog!("Update check at start");
                app.check_automatically(Wanted { at_start: true, regular: false });
            }
        }
    });
    glib::timeout_add_local_once(FIRST_CHECK_DELAY, auto_tick);
}

fn auto_tick() {
    if let Some(app) = CURRENT.with(|c| c.borrow().upgrade()) {
        let due = check_due(&app.config.borrow(), unix_now());
        if due {
            app.check_automatically(Wanted { at_start: false, regular: true });
        }
    }
    glib::timeout_add_local_once(RECHECK_EVERY, auto_tick);
}

impl App {
    /// An automatic check. It joins a retry that is already waiting, and comes
    /// back later when a manual check is running.
    fn check_automatically(self: &Rc<Self>, wanted: Wanted) {
        WANTED.with(|w| w.set(w.get().and(wanted)));
        if RETRY.with(|r| r.borrow().is_some()) {
            return;
        }
        if CHECKING.with(Cell::get) {
            return schedule_retry(RETRY_AFTER[0]);
        }
        self.check_for_updates(false);
    }

    pub(super) fn check_for_updates(self: &Rc<Self>, manual: bool) {
        if CHECKING.with(|c| c.replace(true)) {
            return;
        }
        let weak = Rc::downgrade(self);
        fetch_latest(move |result| {
            CHECKING.with(|c| c.set(false));
            let Some(app) = weak.upgrade() else { return };
            let found = match &result {
                Ok(release) => {
                    dlog!("Update check: newest release is {} (this is {})", release.tag, env!("CARGO_PKG_VERSION"));
                    Found::Newest { tag: release.tag.clone(), newer: is_newer(&release.tag) }
                }
                Err(err) => {
                    eprintln!("update check failed: {err}");
                    dlog!("Update check failed: {err}");
                    Found::Failed
                }
            };
            let now = unix_now();
            let mut failures = FAILURES.with(Cell::get);
            let action = {
                let mut config = app.config.borrow_mut();
                let action = after_check(found, manual, &mut failures, &mut config, now);
                if result.is_ok() {
                    config.save();
                }
                action
            };
            FAILURES.with(|f| f.set(failures));
            if let Ok(release) = &result {
                cancel_retry();
                WANTED.with(Cell::take);
                // Also when the user is not told now: an earlier notification may still be there to click.
                if is_newer(&release.tag) {
                    LATEST.with(|latest| *latest.borrow_mut() = Some(release.clone()));
                }
            }
            match (action, result) {
                (Action::ShowError, Err(err)) => {
                    app.update_message(tr("Could not check for updates"), &trf("Error: {}", &[&err]));
                }
                (Action::RetryIn(seconds), _) => {
                    dlog!("Update check failed, retry {failures} in {seconds} s");
                    schedule_retry(seconds);
                }
                (Action::UpToDate, _) => app.update_message(
                    tr("Stress is up to date"),
                    &trf("You have the newest version ({}).", &[&env!("CARGO_PKG_VERSION")]),
                ),
                (Action::Offer, Ok(release)) => {
                    dlog!("Telling the user about {}", release.tag);
                    if manual || app.window.is_visible() {
                        app.show_update_dialog(release);
                    } else if let Some(application) = app.window.application() {
                        let notification = gio::Notification::new(&trf("Stress {} is available", &[&release.version]));
                        notification.set_body(Some(tr("Click to see what is new and update.")));
                        notification.set_default_action("app.show-update");
                        application.send_notification(Some("update"), &notification);
                    }
                }
                (Action::Nothing, Ok(release)) if is_newer(&release.tag) => {
                    dlog!("Not telling the user about {} again yet (or skipped)", release.tag);
                }
                _ => {}
            }
        });
    }

    fn update_message(&self, heading: &str, body: &str) {
        let dialog = adw::AlertDialog::new(Some(heading), Some(body));
        dialog.add_response("ok", tr("OK"));
        dialog.present(Some(&self.window));
    }

    pub(super) fn show_update_dialog(self: &Rc<Self>, release: Release) {
        let installed = is_installed();
        let mut body = trf("You have version {}.", &[&env!("CARGO_PKG_VERSION")]);
        if !installed {
            body.push_str("\n\n");
            body.push_str(tr("Stress runs from a source folder. Update it with “git pull” and run install.sh."));
        }
        let dialog = adw::AlertDialog::new(Some(&trf("Stress {} is available", &[&release.version])), Some(&body));
        if !release.notes.is_empty() {
            let notes = gtk::Label::builder()
                .label(&release.notes)
                .wrap(true)
                .xalign(0.0)
                .valign(gtk::Align::Start)
                .margin_top(10)
                .margin_bottom(10)
                .margin_start(12)
                .margin_end(12)
                .build();
            let scroll = gtk::ScrolledWindow::builder()
                .child(&notes)
                .min_content_height(120)
                .max_content_height(260)
                .propagate_natural_height(true)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .css_classes(["card"])
                .build();
            dialog.set_extra_child(Some(&scroll));
        }
        dialog.add_response("skip", tr("Skip This Version"));
        dialog.add_response("later", tr("Later"));
        if installed {
            dialog.add_response("update", tr("Update Now"));
            dialog.set_response_appearance("update", adw::ResponseAppearance::Suggested);
            dialog.set_default_response(Some("update"));
        } else {
            dialog.add_response("open", tr("Open GitHub"));
            dialog.set_response_appearance("open", adw::ResponseAppearance::Suggested);
        }
        dialog.set_close_response("later");
        let weak = Rc::downgrade(self);
        dialog.connect_response(None, move |_, response| {
            let Some(app) = weak.upgrade() else { return };
            match response {
                "skip" => {
                    app.config.borrow_mut().skipped_version = Some(release.tag.clone());
                    app.config.borrow().save();
                }
                "open" => gtk::UriLauncher::new(&release.url).launch(Some(&app.window), None::<&gio::Cancellable>, |_| {}),
                "update" => {
                    // Not a "Later": if the update fails, the next check offers it again.
                    app.config.borrow_mut().update_notified = None;
                    app.config.borrow().save();
                    app.install_update(&release);
                }
                _ => {}
            }
        });
        dialog.present(Some(&self.window));
    }

    fn install_update(self: &Rc<Self>, release: &Release) {
        let dialog = adw::AlertDialog::new(
            Some(&trf("Updating to Stress {}", &[&release.version])),
            Some(tr("Downloading and installing the new version. If it has to be built on this computer, this takes a few minutes.")),
        );
        let spinner = gtk::Spinner::builder().spinning(true).build();
        let status = gtk::Label::builder()
            .label(tr("Starting…"))
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["dim-label"])
            .build();
        let status_row = gtk::Box::builder().spacing(10).build();
        status_row.append(&spinner);
        status_row.append(&status);
        let log = gtk::TextView::builder()
            .editable(false)
            .cursor_visible(false)
            .monospace(true)
            .wrap_mode(gtk::WrapMode::WordChar)
            .build();
        let details = gtk::Expander::builder()
            .label(tr("Details"))
            .child(
                &gtk::ScrolledWindow::builder()
                    .min_content_height(160)
                    .hscrollbar_policy(gtk::PolicyType::Never)
                    .child(&log)
                    .build(),
            )
            .build();
        let content = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(12).build();
        content.append(&status_row);
        content.append(&details);
        dialog.set_extra_child(Some(&content));
        dialog.add_response("close", tr("Close"));
        dialog.set_response_enabled("close", false);
        dialog.set_can_close(false);
        dialog.present(Some(&self.window));

        dlog!("Updating to {}", release.tag);
        let argv = ["sh", "-c", INSTALL_SCRIPT, "stresstest-update", &release.tag, &release.version];
        let argv: Vec<&std::ffi::OsStr> = argv.iter().map(|a| a.as_ref()).collect();
        let flags = gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_MERGE;
        let process = match gio::Subprocess::newv(&argv, flags) {
            Ok(process) => process,
            Err(err) => {
                dlog!("The update could not start: {err}");
                dialog.set_can_close(true);
                dialog.force_close();
                return self.update_message(tr("The update failed"), &trf("Error: {}", &[&err]));
            }
        };
        let reader = gio::DataInputStream::new(&process.stdout_pipe().expect("stdout is piped"));
        let buffer = log.buffer();
        let weak = Rc::downgrade(self);
        let version = release.version.clone();
        glib::spawn_future_local(async move {
            let mut output = String::new();
            while let Ok(Some(line)) = reader.read_line_utf8_future(glib::Priority::DEFAULT).await {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                output += line;
                output.push('\n');
                status.set_label(line);
                buffer.insert(&mut buffer.end_iter(), &format!("{line}\n"));
                log.scroll_to_iter(&mut buffer.end_iter(), 0.0, false, 0.0, 1.0);
            }
            let ok = process.wait_future().await.is_ok() && process.is_successful();
            dlog!("Update {}:\n{}", if ok { "installed" } else { "failed" }, crate::debuglog::tail(&output, 40));
            spinner.set_spinning(false);
            spinner.set_visible(false);
            dialog.set_response_enabled("close", true);
            dialog.set_can_close(true);
            if ok {
                dialog.force_close();
                if let Some(app) = weak.upgrade() {
                    app.offer_restart(&version);
                }
            } else {
                dialog.set_heading(Some(tr("The update failed")));
                dialog.set_body(tr("Stress was not changed. See the details below."));
                details.set_expanded(true);
            }
        });
    }

    fn offer_restart(self: &Rc<Self>, version: &str) {
        let dialog = adw::AlertDialog::new(
            Some(&trf("Stress {} is installed", &[&version])),
            Some(tr("Restart Stress to use the new version.")),
        );
        dialog.add_responses(&[("later", tr("Later")), ("restart", tr("Restart Now"))]);
        dialog.set_response_appearance("restart", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("restart"));
        dialog.set_close_response("later");
        let weak = Rc::downgrade(self);
        dialog.connect_response(None, move |_, response| {
            let Some(app) = weak.upgrade() else { return };
            if response != "restart" {
                return;
            }
            // Only one Stress can run, so the new one starts once this has quit.
            let exe = glib::home_dir().join(".local/bin/stresstest");
            let started = std::process::Command::new("sh")
                .arg("-c")
                .arg("sleep 1; exec \"$0\"")
                .arg(&exe)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
            if started.is_ok() {
                if let Some(application) = app.window.application() {
                    application.quit();
                }
            }
        });
        dialog.present(Some(&self.window));
    }

    /// The "Updates" group in Preferences → General.
    pub(super) fn update_preferences_group(self: &Rc<Self>) -> adw::PreferencesGroup {
        let group = adw::PreferencesGroup::builder().title(tr("Updates")).build();
        let on_start = adw::SwitchRow::builder()
            .title(tr("Check when Stress starts"))
            .subtitle(tr("Looks on GitHub each time Stress is opened"))
            .active(self.config.borrow().check_on_start)
            .build();
        let auto = adw::SwitchRow::builder()
            .title(tr("Check for updates automatically"))
            .subtitle(tr("Regularly while Stress runs, from GitHub"))
            .active(self.config.borrow().auto_update_check)
            .build();
        let labels = [tr("Every day"), tr("Every week"), tr("Every month")];
        let days = self.config.borrow().update_interval_days;
        let interval = adw::ComboRow::builder()
            .title(tr("How often"))
            .model(&gtk::StringList::new(&labels))
            .selected(UPDATE_INTERVALS.iter().position(|d| *d == days).unwrap_or(2) as u32)
            .sensitive(self.config.borrow().auto_update_check)
            .build();
        let last = self.config.borrow().last_update_check;
        let when = (last > 0)
            .then(|| glib::DateTime::from_unix_local(last).ok().and_then(|d| d.format("%x").ok()))
            .flatten()
            .map(|d| d.to_string())
            .unwrap_or_else(|| tr("never").to_owned());
        let now = adw::ActionRow::builder()
            .title(tr("Check for updates now"))
            .subtitle(trf("Version {} · last checked: {}", &[&env!("CARGO_PKG_VERSION"), &when]))
            .build();
        let check = gtk::Button::builder().label(tr("Check")).valign(gtk::Align::Center).build();
        now.add_suffix(&check);
        group.add(&on_start);
        group.add(&auto);
        group.add(&interval);
        group.add(&now);

        let weak = Rc::downgrade(self);
        on_start.connect_active_notify(move |row| {
            let Some(app) = weak.upgrade() else { return };
            app.config.borrow_mut().check_on_start = row.is_active();
            app.config.borrow().save();
        });
        let weak = Rc::downgrade(self);
        let interval_row = interval.clone();
        auto.connect_active_notify(move |row| {
            let Some(app) = weak.upgrade() else { return };
            app.config.borrow_mut().auto_update_check = row.is_active();
            app.config.borrow().save();
            interval_row.set_sensitive(row.is_active());
        });
        let weak = Rc::downgrade(self);
        interval.connect_selected_notify(move |row| {
            let Some(app) = weak.upgrade() else { return };
            app.config.borrow_mut().update_interval_days = UPDATE_INTERVALS.get(row.selected() as usize).copied().unwrap_or(30);
            app.config.borrow().save();
        });
        let weak = Rc::downgrade(self);
        check.connect_clicked(move |_| {
            if let Some(app) = weak.upgrade() {
                app.check_for_updates(true);
            }
        });
        group
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400;
    const NOW: i64 = 1_800_000_000;

    fn notified(tag: &str, at: i64) -> Notified {
        Notified { tag: tag.into(), at }
    }

    #[test]
    fn reminds_about_a_new_tag() {
        assert!(should_remind("v0.4.0", Some(&notified("v0.3.9", NOW - 60)), NOW, 7));
    }

    #[test]
    fn same_tag_waits_for_the_interval() {
        assert!(!should_remind("v0.4.0", Some(&notified("v0.4.0", NOW - DAY)), NOW, 7));
        assert!(should_remind("v0.4.0", Some(&notified("v0.4.0", NOW - 7 * DAY)), NOW, 7));
        assert!(should_remind("v0.4.0", Some(&notified("v0.4.0", NOW - DAY)), NOW, 1));
    }

    #[test]
    fn interval_off_means_seven_days() {
        let mut config = Config { auto_update_check: false, update_interval_days: 1, ..Default::default() };
        config.update_notified = Some(notified("v9.0.0", NOW - 2 * DAY));
        let found = || Found::Newest { tag: "v9.0.0".into(), newer: true };
        assert_eq!(after_check(found(), false, &mut 0, &mut config, NOW), Action::Nothing);
        config.update_notified = Some(notified("v9.0.0", NOW - 7 * DAY));
        assert_eq!(after_check(found(), false, &mut 0, &mut config, NOW), Action::Offer);
    }

    #[test]
    fn missing_or_damaged_time_reminds() {
        assert!(should_remind("v0.4.0", None, NOW, 30));
        assert!(should_remind("v0.4.0", Some(&notified("v0.4.0", 0)), NOW, 30));
        assert!(should_remind("v0.4.0", Some(&notified("v0.4.0", NOW + DAY)), NOW, 30));
        let config: Config = serde_json::from_str(r#"{"update_notified": "garbage", "cpu_limit": 80}"#).unwrap();
        assert_eq!(config.update_notified, None);
        assert_eq!(config.cpu_limit, 80.0);
        let config: Config = serde_json::from_str(r#"{"cpu_limit": 80}"#).unwrap();
        assert_eq!(config.update_notified, None);
    }

    #[test]
    fn two_automatic_checks_a_day_tell_once() {
        let mut config = Config { update_interval_days: 1, ..Default::default() };
        let found = || Found::Newest { tag: "v9.0.0".into(), newer: true };
        let mut failures = 0;
        assert_eq!(after_check(found(), false, &mut failures, &mut config, NOW), Action::Offer);
        assert_eq!(after_check(found(), false, &mut failures, &mut config, NOW + 3600), Action::Nothing);
        // A manual check always shows it, and counts as telling.
        assert_eq!(after_check(found(), true, &mut failures, &mut config, NOW + 7200), Action::Offer);
        assert_eq!(after_check(found(), false, &mut failures, &mut config, NOW + DAY), Action::Nothing);
        assert_eq!(after_check(found(), false, &mut failures, &mut config, NOW + 7200 + DAY), Action::Offer);
        // A skipped version stays quiet.
        config.skipped_version = Some("v9.0.0".into());
        assert_eq!(after_check(found(), false, &mut failures, &mut config, NOW + 30 * DAY), Action::Nothing);
    }

    #[test]
    fn failed_automatic_checks_retry_three_times() {
        let mut config = Config::default();
        let mut failures = 0;
        let actions: Vec<Action> =
            (0..5).map(|_| after_check(Found::Failed, false, &mut failures, &mut config, NOW)).collect();
        use Action::*;
        assert_eq!(actions, [RetryIn(120), RetryIn(600), RetryIn(1800), Nothing, Nothing]);
        assert_eq!(config.last_update_check, 0);
        // Success resets the count; a manual failure shows the error and does not retry.
        after_check(Found::Newest { tag: "v0.0.1".into(), newer: false }, false, &mut failures, &mut config, NOW);
        assert_eq!(failures, 0);
        assert_eq!(after_check(Found::Failed, true, &mut failures, &mut config, NOW), ShowError);
        assert_eq!(failures, 0);
        assert_eq!(after_check(Found::Failed, false, &mut failures, &mut config, NOW), RetryIn(120));
    }

    #[test]
    fn regular_check_is_due_after_the_interval() {
        let mut config = Config { update_interval_days: 7, last_update_check: NOW - 6 * DAY, ..Default::default() };
        assert!(!check_due(&config, NOW));
        assert!(check_due(&config, NOW + DAY));
        config.auto_update_check = false;
        assert!(!check_due(&config, NOW + DAY));
    }

    #[test]
    fn a_silent_check_does_not_postpone_the_reminder() {
        // "Later" 30 days ago, and a silent check at start yesterday.
        let mut config = Config { update_interval_days: 30, last_update_check: NOW - DAY, ..Default::default() };
        config.update_notified = Some(notified("v9.0.0", NOW - 30 * DAY));
        assert!(check_due(&config, NOW));
        assert!(!check_due(&config, NOW - 60));
        // One check is enough, also when it stays silent because the version is skipped.
        config.skipped_version = Some("v9.0.0".into());
        let found = Found::Newest { tag: "v9.0.0".into(), newer: true };
        assert_eq!(after_check(found, false, &mut 0, &mut config, NOW), Action::Nothing);
        assert!(!check_due(&config, NOW + 3600));
    }

    #[test]
    fn a_retry_needs_its_setting() {
        let at_start = Wanted { at_start: true, regular: false };
        let regular = Wanted { at_start: false, regular: true };
        let mut config = Config { check_on_start: false, auto_update_check: true, ..Default::default() };
        assert!(!at_start.still_on(&config));
        assert!(regular.still_on(&config));
        assert!(at_start.and(regular).still_on(&config));
        config.auto_update_check = false;
        assert!(!at_start.and(regular).still_on(&config));
        assert!(!Wanted::default().still_on(&Config { check_on_start: true, ..Default::default() }));
    }

    #[test]
    fn versions() {
        assert_eq!(parse_version("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_version("0.2"), Some((0, 2, 0)));
        assert_eq!(parse_version("v1.2.3.4"), None);
        assert_eq!(parse_version("v1.2.3; rm -rf /"), None);
        assert_eq!(parse_version("latest"), None);
        assert!(is_newer("v99.0.0"));
        assert!(!is_newer(&format!("v{}", env!("CARGO_PKG_VERSION"))));
        assert!(!is_newer("v0.0.1"));
    }

    #[test]
    fn notes() {
        let text = plain_notes("## What's new\n- **Updates** from `GitHub`\n```\ncode\n```");
        assert_eq!(text, "What's new\n• Updates from GitHub\ncode");
    }
}
