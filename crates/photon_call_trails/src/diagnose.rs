//! "Diagnose Code Navigation": asks the language server behind the file at the cursor what it sees
//! there, and opens a report that names the root cause, to read or to share. Nothing is guessed:
//! every line of the report is an answer from the server or from Photon.

use std::{sync::Arc, time::Duration};

use editor::Editor;
use gpui::{AppContext as _, AsyncWindowContext, Context, Entity, TaskExt as _, Window};
use language::{Buffer, ToPoint as _};
use project::Project;
use util::ResultExt as _;
use workspace::{Toast, Workspace, notifications::NotificationId};

use crate::{
    DiagnoseNavigation, LIST_SOURCE_FOLDERS, build_error_summary, build_files_with_errors,
    first_build_error, modules_without, parse_source_folders, server_offering,
};

/// A busy server (one still loading a large project) gets this long per question.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Probe<T> {
    Answered(T),
    Failed(String),
    TimedOut,
}

impl<T> Probe<T> {
    fn from_connection<R>(result: util::ConnectionResult<R>, answer: impl FnOnce(R) -> T) -> Self {
        match result {
            util::ConnectionResult::Result(Ok(response)) => Probe::Answered(answer(response)),
            util::ConnectionResult::Result(Err(error)) => Probe::Failed(format!("{error:#}")),
            util::ConnectionResult::ConnectionReset => {
                Probe::Failed("the server reset the connection".into())
            }
            util::ConnectionResult::Timeout => Probe::TimedOut,
        }
    }
}

/// The innermost symbol the server reports around the cursor.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SymbolAtCursor {
    pub name: String,
    /// The cursor is on the symbol's name, not just inside its body.
    pub on_name: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ServerFacts {
    pub name: String,
    pub version: Option<String>,
    /// Where the server keeps what it learned about the project (jdtls's `-data`).
    pub workspace_folder: Option<String>,
    pub offers_call_hierarchy: bool,
    /// The names it returns for the cursor.
    pub call_hierarchy: Probe<Vec<String>>,
    pub definitions: Probe<usize>,
    pub hover: Probe<bool>,
    /// How many symbols it sees in the file, and the one around the cursor.
    pub symbols: Probe<(usize, Option<SymbolAtCursor>)>,
    /// The modules it loaded, when it can say.
    pub modules: Option<Vec<String>>,
    /// Whether the file is outside every source folder it loaded, when it can say.
    pub outside_modules: Option<bool>,
    /// What it reports working on right now, like "Importing Gradle project(s) 40%".
    pub busy: Vec<String>,
    /// What its own log says about this session's import (jdtls only).
    pub log: Option<JdtlsLog>,
}

/// The current session of jdtls's log (`<workspace>/.metadata/.log`), as far as importing goes.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct JdtlsLog {
    pub import_finished: bool,
    pub projects_imported: usize,
    /// Error and warning messages, oldest first.
    pub problems: Vec<String>,
}

/// Reads the last session of an Eclipse-format log: `!ENTRY <plugin> <severity> …` then
/// `!MESSAGE …`, where severity 4 is an error and 2 a warning.
pub(crate) fn parse_jdtls_log(text: &str) -> JdtlsLog {
    let session = text.rfind("!SESSION").map_or(text, |start| &text[start..]);
    let mut log = JdtlsLog::default();
    let mut severity = None;
    // The deepest cause in the stack under the last problem, or the stack's first line.
    let mut cause: Option<String> = None;
    let mut in_stack = false;
    let add_cause = |log: &mut JdtlsLog, cause: &mut Option<String>| {
        if let (Some(cause), Some(problem)) = (cause.take(), log.problems.last_mut()) {
            problem.push_str(&format!(" (caused by {cause})"));
        }
    };
    for line in session.lines() {
        if line.starts_with("!STACK") {
            in_stack = true;
            continue;
        }
        if in_stack && !line.starts_with('!') {
            let line = line.trim();
            if let Some(deeper) = line.strip_prefix("Caused by: ") {
                cause = Some(deeper.chars().take(300).collect());
            } else if cause.is_none() && !line.is_empty() && !line.starts_with("at ") {
                cause = Some(line.chars().take(300).collect());
            }
            continue;
        }
        if line.starts_with("!ENTRY") || line.starts_with("!SESSION") {
            add_cause(&mut log, &mut cause);
            in_stack = false;
        }
        if let Some(entry) = line.strip_prefix("!ENTRY ") {
            severity = entry
                .split_whitespace()
                .nth(1)
                .and_then(|level| level.parse::<u8>().ok());
        } else if let Some(message) = line.strip_prefix("!MESSAGE ") {
            let message = message.trim();
            if message == ">> initialization job finished" {
                log.import_finished = true;
            }
            if let Some(count) = message
                .strip_prefix("Progressive import: reporting ")
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|count| count.parse::<usize>().ok())
            {
                log.projects_imported += count;
            }
            if matches!(severity, Some(2 | 4)) {
                log.problems.push(message.chars().take(300).collect());
            } else {
                // A stack under an informational entry isn't a problem's cause.
                cause = None;
            }
            severity = None;
        }
    }
    add_cause(&mut log, &mut cause);
    log
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Facts {
    pub language: String,
    pub file: String,
    pub line: u32,
    pub column: u32,
    /// The position as sent to the server: zero-based line and UTF-16 character.
    pub sent_position: (u32, u32),
    pub word: String,
    pub errors_in_file: usize,
    pub server: Option<ServerFacts>,
    /// What Photon's own call hierarchy request found, as the panel shows it.
    pub photon_found: Probe<usize>,
    /// A build file with an error from the server, and the line that names it.
    pub build_error: Option<(String, String)>,
    /// Maven and Gradle files in the file's folder and each folder above it, up to the project.
    pub build_files: Vec<String>,
    /// The Gradle wrapper of the build holding the file, when it has one.
    pub gradle: Option<GradleFacts>,
    /// Java major versions installed on this machine, and which one jdtls would start with.
    pub java_versions: Vec<u32>,
}

/// What the project's Gradle wrapper asks for, and whether this machine can get it. jdtls fetches
/// the wrapper's Gradle before it can read the build, and says nothing while that hangs.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct GradleFacts {
    /// The folder holding `gradle/wrapper`, relative to the project; empty for its root.
    pub folder: String,
    pub version: Option<String>,
    /// Where the wrapper downloads Gradle from.
    pub host: Option<String>,
    /// Gradle of that version is already in the Gradle user home's `wrapper/dists`.
    pub downloaded: bool,
    /// Whether the download host's name resolves; `None` when it didn't need checking.
    pub host_resolves: Option<bool>,
    /// Setting names in `~/.gradle/gradle.properties` about proxies and repositories, never
    /// their values, which can be passwords.
    pub settings: Vec<String>,
}

/// The Gradle version and download host in a `gradle-wrapper.properties`.
pub(crate) fn parse_wrapper(properties: &str) -> (Option<String>, Option<String>) {
    let Some(url) = properties.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key.trim() == "distributionUrl")
            .then(|| value.trim().replace("\\:", ":").replace("\\=", "="))
    }) else {
        return (None, None);
    };
    let host = url
        .split_once("://")
        .and_then(|(_, rest)| rest.split(['/', ':']).next())
        .filter(|host| !host.is_empty())
        .map(str::to_string);
    let version = url
        .rsplit('/')
        .next()
        .and_then(|file| file.strip_prefix("gradle-"))
        .and_then(|rest| {
            rest.strip_suffix("-bin.zip")
                .or_else(|| rest.strip_suffix("-all.zip"))
        })
        .map(str::to_string);
    (version, host)
}

/// The names of proxy and repository settings in a `gradle.properties`, never their values.
pub(crate) fn gradle_setting_names(properties: &str) -> Vec<String> {
    properties
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.starts_with('#') || line.starts_with('!') {
                return None;
            }
            let key = line.split(['=', ':']).next()?.trim();
            let lower = key.to_ascii_lowercase();
            let relevant = [
                "proxy",
                "repo",
                "url",
                "nexus",
                "artifactory",
                "maven",
                "credential",
            ]
            .iter()
            .any(|word| lower.contains(word));
            (relevant && !key.is_empty()).then(|| key.to_string())
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Verdict {
    pub title: String,
    pub why: String,
    pub fix: String,
}

pub(crate) fn verdict(facts: &Facts) -> Verdict {
    let language = &facts.language;
    let share = "If that doesn't fix it, share this report.";
    let Some(server) = &facts.server else {
        return Verdict {
            title: format!("No language server is running for this {language} file"),
            why: "Nothing can answer navigation questions for it.".into(),
            fix: "Open the language server menu in the status bar to start one, or set one up."
                .into(),
        };
    };
    let name = &server.name;
    let fresh_workspace = match &server.workspace_folder {
        Some(folder) => format!(
            "Quit Photon, delete `{folder}` (only {name}'s saved copy of the project), reopen \
             the project and wait for {language} to finish loading. {share}"
        ),
        None => format!("Restart {name} from the language server menu. {share}"),
    };
    if !server.offers_call_hierarchy {
        return Verdict {
            title: format!("{name} doesn't offer call hierarchy"),
            why: "It didn't list call hierarchy among the features it supports.".into(),
            fix: "Use another language server for this language, if one exists.".into(),
        };
    }
    match &server.call_hierarchy {
        Probe::TimedOut => {
            return Verdict {
                title: format!("{name} didn't answer"),
                why: format!(
                    "It gave no answer within {} seconds; it may still be loading the project.",
                    PROBE_TIMEOUT.as_secs()
                ),
                fix: format!(
                    "Wait for the {language} progress in the status bar to finish, then diagnose again. {share}"
                ),
            };
        }
        Probe::Failed(error) => {
            return Verdict {
                title: format!("{name} answered with an error"),
                why: error.clone(),
                fix: fresh_workspace,
            };
        }
        Probe::Answered(names) if !names.is_empty() => {
            return if facts.photon_found == Probe::Answered(0) {
                Verdict {
                    title: "Photon dropped the language server's answer".into(),
                    why: format!(
                        "{name} returned {} for the cursor, but Photon's own request found nothing.",
                        names.join(", ")
                    ),
                    fix: "This is a bug in Photon. Please share this report.".into(),
                }
            } else {
                Verdict {
                    title: "Call hierarchy works here".into(),
                    why: format!("{name} returned {} for the cursor.", names.join(", ")),
                    fix: "Press ⌘K ⌘H again. If it failed before, the server was probably still loading."
                        .into(),
                }
            };
        }
        Probe::Answered(_) => {}
    }
    if let Some((file, summary)) = &facts.build_error {
        return Verdict {
            title: format!("{language} couldn't load this project's build"),
            why: format!("{name} reports an error in {file}: {summary}"),
            fix: format!(
                "Fix the error in {file} (often a dependency or plugin it can't download: check \
                 VPN and repository access), then click Try Again in the Call Hierarchy panel."
            ),
        };
    }
    let loaded_nothing = server
        .modules
        .as_ref()
        .is_some_and(|modules| modules.is_empty());
    if server.outside_modules == Some(true) || loaded_nothing {
        if !server.busy.is_empty() {
            return Verdict {
                title: format!("{language} is still loading the project"),
                why: format!("{name} is working on: {}.", server.busy.join("; ")),
                fix: "Wait for it to finish (the status bar shows its progress); the Call \
                      Hierarchy panel tries again by itself. A first import of a large build \
                      can take several minutes."
                    .into(),
            };
        }
        // A log can count a project while none of the build's modules loaded.
        if let Some(log) = server
            .log
            .as_ref()
            .filter(|log| log.projects_imported == 0 || loaded_nothing)
        {
            if let Some(problem) = log.problems.first() {
                return Verdict {
                    title: format!("{language} couldn't import the build"),
                    why: format!("{name}'s log says: {problem}"),
                    fix: "Fix what the log names (often a dependency repository it can't \
                          reach or log in to, so check VPN and credentials, or the Java version \
                          the build needs), then click Try Again in the Call Hierarchy panel."
                        .into(),
                };
            }
            if loaded_nothing
                && let Some(gradle) = facts.gradle.as_ref().filter(|gradle| !gradle.downloaded)
            {
                let version = gradle.version.as_deref().unwrap_or("the wrapper's version");
                let host = gradle.host.as_deref().unwrap_or("its download host");
                let folder = if gradle.folder.is_empty() {
                    "the project's root".to_string()
                } else {
                    format!("`{}`", gradle.folder)
                };
                return if gradle.host_resolves == Some(false) {
                    Verdict {
                        title: format!("{language} can't download the project's Gradle"),
                        why: format!(
                            "The build needs Gradle {version} from {host}. It isn't downloaded \
                             on this Mac, and {host} doesn't resolve, so {name} can't start Gradle \
                             to read the build."
                        ),
                        fix: format!(
                            "Connect to the network or VPN that reaches {host}, then click Try \
                             Again in the Call Hierarchy panel."
                        ),
                    }
                } else {
                    Verdict {
                        title: "The project's Gradle isn't downloaded yet".into(),
                        why: format!(
                            "The build needs Gradle {version} from {host}, and it isn't in this \
                             Mac's Gradle downloads. {name} has to fetch it before it can read \
                             the build, and its log shows no progress."
                        ),
                        fix: format!(
                            "In a terminal, run `./gradlew --version` in {folder}: it downloads \
                             Gradle with your own settings. Then click Try Again in the Call \
                             Hierarchy panel."
                        ),
                    }
                };
            }
            if log.import_finished && loaded_nothing {
                return if facts.build_files.is_empty() {
                    Verdict {
                        title: format!("{language} found no build for this file"),
                        why: format!(
                            "There's no pom.xml or build.gradle in {}'s folder or any folder \
                             above it in the project, so {name} has no project to put it in.",
                            facts.file
                        ),
                        fix: "Open the folder that holds the build as the project, or add the \
                              source folder to lsp.jdtls.settings.java.project.sourcePaths."
                            .into(),
                    }
                } else {
                    Verdict {
                        title: format!("{language} didn't import the build"),
                        why: format!(
                            "{name} finished starting and logged no error, yet imported no \
                             project, though {} is there.",
                            facts.build_files.join(", ")
                        ),
                        fix: fresh_workspace,
                    }
                };
            }
        }
    }
    if server.outside_modules == Some(true) {
        let modules = server
            .modules
            .as_ref()
            .filter(|modules| !modules.is_empty())
            .map_or("none".to_string(), |modules| modules.join(", "));
        return Verdict {
            title: format!("{language} hasn't loaded this file's module"),
            why: format!(
                "{} isn't in the source folders of the modules {name} loaded: {modules}.",
                facts.file
            ),
            fix: format!(
                "Check that the module is part of the build (settings.gradle or the parent \
                 pom.xml), then click Try Again in the Call Hierarchy panel. {}",
                "If it is, a stale workspace can cause this: ".to_string() + &fresh_workspace
            ),
        };
    }
    match &server.symbols {
        Probe::Answered((0, _)) => Verdict {
            title: format!("{name} sees no code in this file"),
            why: format!(
                "It returns no classes or methods for {}, so it isn't treating the file as part \
                 of a project.",
                facts.file
            ),
            fix: fresh_workspace,
        },
        Probe::Answered((_, Some(symbol))) if symbol.on_name => Verdict {
            title: format!(
                "{name} knows `{}` but returns no call hierarchy for it",
                symbol.name
            ),
            why: format!(
                "The cursor is on `{}`'s name, which the server reports as a symbol, yet it \
                 answers the call hierarchy question with nothing.",
                symbol.name
            ),
            fix: fresh_workspace,
        },
        Probe::Answered((_, Some(symbol))) => Verdict {
            title: "The cursor isn't on a function's name".into(),
            why: format!(
                "It's inside `{}`, on `{}`. Call hierarchy starts from a function's name.",
                symbol.name, facts.word
            ),
            fix: format!(
                "Put the cursor on `{}`'s name and press ⌘K ⌘H.",
                symbol.name
            ),
        },
        _ => Verdict {
            title: format!("{name} returns nothing at this spot"),
            why: format!("It found no function at the cursor, on `{}`.", facts.word),
            fix: fresh_workspace,
        },
    }
}

fn describe<T>(probe: &Probe<T>, answered: impl FnOnce(&T) -> String) -> String {
    match probe {
        Probe::Answered(value) => answered(value),
        Probe::Failed(error) => format!("failed: {error}"),
        Probe::TimedOut => format!("no answer in {} s", PROBE_TIMEOUT.as_secs()),
    }
}

pub(crate) fn report(facts: &Facts, verdict: &Verdict, photon_version: &str) -> String {
    let yes_no = |value: bool| if value { "yes" } else { "no" };
    let mut rows = vec![
        (
            "File".to_string(),
            format!(
                "`{}`, line {}, column {}, on `{}`",
                facts.file, facts.line, facts.column, facts.word
            ),
        ),
        (
            "Position sent to the server".to_string(),
            format!(
                "line {}, character {} (zero-based, UTF-16)",
                facts.sent_position.0, facts.sent_position.1
            ),
        ),
        ("Language".to_string(), facts.language.clone()),
        (
            "Call hierarchy, as Photon showed it".to_string(),
            describe(&facts.photon_found, |count| format!("{count} found")),
        ),
    ];
    match &facts.server {
        None => rows.push(("Language server".into(), "none running".into())),
        Some(server) => {
            rows.push((
                "Language server".into(),
                match &server.version {
                    Some(version) => format!("{} {version}", server.name),
                    None => server.name.clone(),
                },
            ));
            rows.push((
                "Offers call hierarchy".into(),
                yes_no(server.offers_call_hierarchy).into(),
            ));
            rows.push((
                "Call hierarchy, asked directly".into(),
                describe(&server.call_hierarchy, |names| {
                    if names.is_empty() {
                        "nothing".into()
                    } else {
                        names.join(", ")
                    }
                }),
            ));
            rows.push((
                "Go to definition".into(),
                describe(&server.definitions, |count| format!("{count} found")),
            ));
            rows.push((
                "Hover".into(),
                describe(&server.hover, |found| yes_no(*found).into()),
            ));
            rows.push((
                "Symbols in this file".into(),
                describe(&server.symbols, |(count, around)| match around {
                    Some(symbol) if symbol.on_name => {
                        format!("{count}; the cursor is on `{}`'s name", symbol.name)
                    }
                    Some(symbol) => format!("{count}; the cursor is inside `{}`", symbol.name),
                    None => format!("{count}; none around the cursor"),
                }),
            ));
            rows.push((
                "Modules loaded".into(),
                match &server.modules {
                    Some(modules) if modules.is_empty() => "none".into(),
                    Some(modules) => modules.join(", "),
                    None => "the server can't say".into(),
                },
            ));
            rows.push((
                "File in a loaded module".into(),
                match server.outside_modules {
                    Some(outside) => yes_no(!outside).into(),
                    None => "the server can't say".into(),
                },
            ));
            if let Some(folder) = &server.workspace_folder {
                rows.push(("Server's saved workspace".into(), format!("`{folder}`")));
            }
        }
    }
    rows.push((
        "Build errors".into(),
        match &facts.build_error {
            Some((file, summary)) => format!("{file}: {summary}"),
            None => "none".into(),
        },
    ));
    rows.push((
        "Errors in this file".into(),
        facts.errors_in_file.to_string(),
    ));
    if let Some(server) = &facts.server {
        rows.push((
            "Server is working on".into(),
            if server.busy.is_empty() {
                "nothing".into()
            } else {
                server.busy.join("; ")
            },
        ));
        if let Some(log) = &server.log {
            rows.push((
                "Import, from the server's log".into(),
                if log.import_finished {
                    format!("finished; {} projects imported", log.projects_imported)
                } else {
                    format!("not finished; {} projects so far", log.projects_imported)
                },
            ));
            rows.push((
                "Errors in the server's log".into(),
                if log.problems.is_empty() {
                    "none".into()
                } else {
                    log.problems
                        .iter()
                        .rev()
                        .take(3)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(" / ")
                },
            ));
        }
    }
    if let Some(gradle) = &facts.gradle {
        let mut wrapper = gradle
            .version
            .clone()
            .unwrap_or_else(|| "unknown version".into());
        if let Some(host) = &gradle.host {
            wrapper.push_str(&format!(" from {host}"));
        }
        if !gradle.folder.is_empty() {
            wrapper.push_str(&format!(", in `{}`", gradle.folder));
        }
        rows.push(("Gradle wrapper".into(), wrapper));
        rows.push((
            "Gradle downloaded".into(),
            if gradle.downloaded { "yes" } else { "no" }.into(),
        ));
        if let Some(resolves) = gradle.host_resolves {
            rows.push((
                "Download host resolves".into(),
                if resolves { "yes" } else { "no" }.into(),
            ));
        }
        rows.push((
            "Gradle settings in ~/.gradle/gradle.properties".into(),
            if gradle.settings.is_empty() {
                "none about proxies or repositories".into()
            } else {
                gradle.settings.join(", ")
            },
        ));
    }
    if !facts.java_versions.is_empty() {
        rows.push((
            "Java versions installed".into(),
            facts
                .java_versions
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", "),
        ));
    }
    rows.push((
        "Build files above this file".into(),
        if facts.build_files.is_empty() {
            "none".into()
        } else {
            facts.build_files.join(", ")
        },
    ));

    let mut text = format!(
        "# Code navigation diagnosis\n\n**{}**\n\n**Why:** {}\n\n**Fix:** {}\n\n## What was checked\n\n| Check | Result |\n|---|---|\n",
        verdict.title, verdict.why, verdict.fix
    );
    for (check, result) in rows {
        text.push_str(&format!("| {check} | {} |\n", result.replace('|', "\\|")));
    }
    text.push_str(&format!(
        "\nPhoton {photon_version}, {} {}\n\n## Ask for help\n\nThis report has file paths, module names and the word under the cursor, but no source code. Paste it to the Photon team, or to an AI assistant with:\n\n> Photon's code navigation finds nothing at this spot in my project. Below is its diagnosis report. What's the root cause, and exactly what should I change to fix it?\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    text
}

pub(crate) fn diagnose(
    workspace: &mut Workspace,
    _: &DiagnoseNavigation,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let toast = NotificationId::unique::<DiagnoseNavigation>();
    let cursor = workspace.active_item_as::<Editor>(cx).and_then(|editor| {
        editor.update(cx, |editor, cx| {
            let head = editor.selections.newest_anchor().head();
            editor.buffer().read(cx).text_anchor_for_position(head, cx)
        })
    });
    let Some((buffer, position)) = cursor else {
        workspace.show_toast(
            Toast::new(
                toast,
                "Put the cursor where navigation fails in a file, then diagnose again.",
            ),
            cx,
        );
        return;
    };
    workspace.show_toast(Toast::new(toast.clone(), "Diagnosing code navigation…"), cx);
    let project = workspace.project().clone();
    let photon_version = release_channel::AppVersion::global(cx).to_string();
    cx.spawn_in(window, async move |workspace, cx| {
        let facts = gather(&project, &buffer, position, cx).await?;
        let verdict = verdict(&facts);
        log::info!("navigation diagnosis: {}: {}", verdict.title, verdict.why);
        let text = report(&facts, &verdict, &photon_version);
        let markdown = project
            .read_with(cx, |project, _| {
                project.languages().language_for_name("Markdown")
            })
            .await
            .ok();
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.dismiss_toast(&toast, cx);
            let buffer = project.update(cx, |project, cx| {
                project.create_local_buffer(&text, markdown, false, cx)
            });
            let editor = cx.new(|cx| Editor::for_buffer(buffer, Some(project.clone()), window, cx));
            workspace.add_item_to_active_pane(Box::new(editor), None, true, window, cx);
        })
    })
    .detach_and_log_err(cx);
}

async fn gather(
    project: &Entity<Project>,
    buffer: &Entity<Buffer>,
    position: language::Anchor,
    cx: &mut AsyncWindowContext,
) -> anyhow::Result<Facts> {
    let (mut facts, server, abs_path, photon_request, build_files) = cx.update(|_, cx| {
        let snapshot = buffer.read(cx).snapshot();
        let point = position.to_point(&snapshot);
        let utf16 = snapshot.point_to_point_utf16(point);
        let (word, _) = snapshot.surrounding_word(position, None);
        let errors_in_file = snapshot
            .diagnostics_in_range::<usize, usize>(0..snapshot.len(), false)
            .filter(|entry| entry.diagnostic.severity == lsp::DiagnosticSeverity::ERROR)
            .count();
        let lsp_store = project.read(cx).lsp_store();
        let server_ids = lsp_store.update(cx, |lsp_store, cx| {
            buffer.update(cx, |buffer, cx| {
                lsp_store.language_servers_for_local_buffer(buffer, cx)
            })
        });
        let servers = server_ids
            .iter()
            .filter_map(|id| lsp_store.read(cx).language_server_for_id(*id))
            .collect::<Vec<_>>();
        let offers_call_hierarchy =
            |server: &Arc<lsp::LanguageServer>| match server.capabilities().call_hierarchy_provider
            {
                Some(lsp::CallHierarchyServerCapability::Simple(supported)) => supported,
                Some(lsp::CallHierarchyServerCapability::Options(_)) => true,
                None => false,
            };
        let server = servers
            .iter()
            .find(|server| offers_call_hierarchy(server))
            .or(servers.first())
            .cloned();
        let buffer_ref = buffer.read(cx);
        let facts = Facts {
            language: buffer_ref
                .language()
                .map_or("This".to_string(), |language| language.name().to_string()),
            file: buffer_ref
                .file()
                .map(|file| file.path().as_unix_str().to_string())
                .unwrap_or_default(),
            line: point.row + 1,
            column: point.column + 1,
            sent_position: (utf16.row, utf16.column),
            word: snapshot.text_for_range(word).collect::<String>(),
            errors_in_file,
            server: server.as_ref().map(|server| {
                let arguments = server
                    .binary()
                    .arguments
                    .iter()
                    .map(|argument| argument.to_string_lossy().to_string())
                    .collect::<Vec<_>>();
                ServerFacts {
                    name: server.name().0.to_string(),
                    version: server
                        .readable_version()
                        .or(server.version())
                        .map(|version| version.to_string()),
                    workspace_folder: arguments
                        .iter()
                        .position(|argument| argument == "-data")
                        .and_then(|index| arguments.get(index + 1).cloned()),
                    offers_call_hierarchy: offers_call_hierarchy(server),
                    call_hierarchy: Probe::TimedOut,
                    definitions: Probe::TimedOut,
                    hover: Probe::TimedOut,
                    symbols: Probe::TimedOut,
                    modules: None,
                    outside_modules: None,
                    busy: busy_work(&lsp_store, server.server_id(), cx),
                    log: None,
                }
            }),
            photon_found: Probe::TimedOut,
            build_error: None,
            build_files: build_files_above(project, buffer_ref, cx),
            gradle: None,
            java_versions: Vec::new(),
        };
        let abs_path = buffer_ref
            .file()
            .and_then(|file| file.as_local())
            .map(|file| file.abs_path(cx));
        let photon_request = project.update(cx, |project, cx| {
            project.prepare_call_hierarchy(buffer, position, cx)
        });
        let build_files = build_files_with_errors(project, buffer, cx);
        (facts, server, abs_path, photon_request, build_files)
    })?;

    facts.photon_found = match photon_request.await {
        Ok(items) => Probe::Answered(items.map_or(0, |items| items.len())),
        Err(error) => Probe::Failed(format!("{error:#}")),
    };
    facts.build_error = first_build_error(project, build_files, cx)
        .await
        .map(|error| {
            (
                error.path.path.as_unix_str().to_string(),
                build_error_summary(&error.message).to_string(),
            )
        });

    let fs = cx.update(|_, cx| project.read(cx).fs().clone())?;
    let wrapper = cx.update(|_, cx| gradle_wrapper_above(project, buffer.read(cx), cx))?;
    if let Some((folder, wrapper_path)) = wrapper {
        // The Gradle home the server was told to use, if any, before the usual places.
        let configured_home = cx.update(|_, cx| {
            let name = facts.server.as_ref()?.name.clone();
            <project::project_settings::ProjectSettings as settings::Settings>::get_global(cx)
                .lsp
                .get(&language::LanguageServerName(name.into()))?
                .settings
                .as_ref()?
                .pointer("/java/import/gradle/user/home")?
                .as_str()
                .map(
                    |home| match (home.strip_prefix("~/"), std::env::var_os("HOME")) {
                        (Some(rest), Some(user)) => std::path::Path::new(&user).join(rest),
                        _ => std::path::PathBuf::from(home),
                    },
                )
        })?;
        facts.gradle =
            Some(gradle_facts(folder, &wrapper_path, configured_home, fs.as_ref(), cx).await);
    }
    // Photon's Java setup is installed with the app; without it (as in tests) there's no scan.
    let java_scan = cx.update(|_, cx| {
        cx.has_global::<photon_navigation::JavaSetup>()
            .then(|| photon_navigation::real_detect()(project, cx))
    })?;
    if let Some(java_scan) = java_scan {
        let mut java_versions: Vec<u32> = java_scan
            .await
            .installs
            .iter()
            .map(|install| install.major)
            .collect();
        java_versions.sort_unstable();
        java_versions.dedup();
        facts.java_versions = java_versions;
    }
    let log_path = facts
        .server
        .as_ref()
        .and_then(|server| server.workspace_folder.as_ref())
        .map(|folder| std::path::Path::new(folder).join(".metadata/.log"));
    if let Some(log_path) = log_path
        && let Ok(text) = fs.load(&log_path).await
        && let Some(server) = facts.server.as_mut()
    {
        server.log = Some(parse_jdtls_log(&text));
    }
    let (Some(server), Some(abs_path), Some(server_facts)) =
        (server, abs_path, facts.server.as_mut())
    else {
        return Ok(facts);
    };
    let uri = lsp::Uri::from_file_path(&abs_path)
        .map_err(|()| anyhow::anyhow!("{} isn't a valid file URI", abs_path.display()))?;
    let at = lsp::TextDocumentPositionParams {
        text_document: lsp::TextDocumentIdentifier { uri: uri.clone() },
        position: lsp::Position::new(facts.sent_position.0, facts.sent_position.1),
    };
    // Asked together, so a busy server costs one time limit, not one per question.
    let server_id = server.server_id();
    let source_folders = cx.update(|_, cx| {
        server_offering(project, server_id, LIST_SOURCE_FOLDERS, cx).map(|server| {
            server.request::<lsp::request::ExecuteCommand>(
                lsp::ExecuteCommandParams {
                    command: LIST_SOURCE_FOLDERS.to_string(),
                    arguments: Vec::new(),
                    work_done_progress_params: Default::default(),
                },
                PROBE_TIMEOUT,
            )
        })
    })?;
    let source_folders = async move {
        match source_folders {
            Some(request) => Some(request.await),
            None => None,
        }
    };
    let (call_hierarchy, definitions, hover, symbols, source_folders) = futures::join!(
        server.request::<lsp::request::CallHierarchyPrepare>(
            lsp::CallHierarchyPrepareParams {
                text_document_position_params: at.clone(),
                work_done_progress_params: Default::default(),
            },
            PROBE_TIMEOUT,
        ),
        server.request::<lsp::request::GotoDefinition>(
            lsp::GotoDefinitionParams {
                text_document_position_params: at.clone(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
            PROBE_TIMEOUT,
        ),
        server.request::<lsp::request::HoverRequest>(
            lsp::HoverParams {
                text_document_position_params: at.clone(),
                work_done_progress_params: Default::default(),
            },
            PROBE_TIMEOUT,
        ),
        server.request::<lsp::request::DocumentSymbolRequest>(
            lsp::DocumentSymbolParams {
                text_document: lsp::TextDocumentIdentifier { uri },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
            PROBE_TIMEOUT,
        ),
        source_folders,
    );
    server_facts.call_hierarchy = Probe::from_connection(call_hierarchy, |items| {
        items
            .unwrap_or_default()
            .into_iter()
            .map(|item| item.name)
            .collect()
    });
    server_facts.definitions = Probe::from_connection(definitions, |response| match response {
        Some(lsp::GotoDefinitionResponse::Scalar(_)) => 1,
        Some(lsp::GotoDefinitionResponse::Array(locations)) => locations.len(),
        Some(lsp::GotoDefinitionResponse::Link(links)) => links.len(),
        None => 0,
    });
    server_facts.hover = Probe::from_connection(hover, |hover| hover.is_some());
    server_facts.symbols =
        Probe::from_connection(symbols, |response| symbols_around(response, at.position));

    if let Some(answer) = source_folders
        && let Some(folders) = answer
            .into_response()
            .log_err()
            .flatten()
            .as_ref()
            .and_then(parse_source_folders)
    {
        let mut modules = Vec::new();
        for (_, module) in &folders {
            if !module.is_empty() && !modules.contains(module) {
                modules.push(module.clone());
            }
        }
        let outside = modules_without(&abs_path, folders, fs.as_ref()).await;
        let server_facts = facts.server.as_mut().expect("checked above");
        server_facts.outside_modules = Some(outside.is_some());
        server_facts.modules = Some(modules);
    }
    Ok(facts)
}

/// The nearest `gradle/wrapper/gradle-wrapper.properties` at or above the buffer's folder: the
/// folder holding it, relative to the project, and its absolute path.
fn gradle_wrapper_above(
    project: &Entity<Project>,
    buffer: &Buffer,
    cx: &gpui::App,
) -> Option<(String, std::path::PathBuf)> {
    let file = buffer.file()?;
    let worktree = project.read(cx).worktree_for_id(file.worktree_id(cx), cx)?;
    let worktree = worktree.read(cx);
    let wrapper =
        util::rel_path::RelPath::from_unix_str("gradle/wrapper/gradle-wrapper.properties").ok()?;
    let mut folder = file.path().parent();
    while let Some(dir) = folder {
        let path = dir.join(wrapper);
        if worktree.entry_for_path(&path).is_some() {
            return Some((
                dir.as_unix_str().to_string(),
                worktree.abs_path().join(path.as_std_path()),
            ));
        }
        folder = dir.parent();
    }
    None
}

/// Reads the wrapper, then looks in the Gradle user home for its Gradle and for proxy and
/// repository settings. Only when that Gradle isn't there does it check that the download host's
/// name resolves; nothing is downloaded or sent.
async fn gradle_facts(
    folder: String,
    wrapper_path: &std::path::Path,
    configured_home: Option<std::path::PathBuf>,
    fs: &dyn fs::Fs,
    cx: &mut AsyncWindowContext,
) -> GradleFacts {
    let (version, host) = fs
        .load(wrapper_path)
        .await
        .map(|text| parse_wrapper(&text))
        .unwrap_or_default();
    let gradle_home = configured_home
        .or_else(|| std::env::var_os("GRADLE_USER_HOME").map(std::path::PathBuf::from))
        .or_else(|| {
            std::env::var_os("HOME").map(|home| std::path::Path::new(&home).join(".gradle"))
        });
    let mut downloaded = false;
    let mut settings = Vec::new();
    if let Some(gradle_home) = &gradle_home {
        if let Some(version) = &version {
            for kind in ["bin", "all"] {
                let dists = gradle_home.join(format!("wrapper/dists/gradle-{version}-{kind}"));
                if let Ok(mut entries) = fs.read_dir(&dists).await {
                    use futures::StreamExt as _;
                    while let Some(Ok(entry)) = entries.next().await {
                        if fs.is_dir(&entry.join(format!("gradle-{version}"))).await {
                            downloaded = true;
                        }
                    }
                }
            }
        }
        if let Ok(text) = fs.load(&gradle_home.join("gradle.properties")).await {
            settings = gradle_setting_names(&text);
        }
    }
    let host_resolves = match (&host, downloaded) {
        (Some(host), false) => Some(resolves(host.clone(), cx).await),
        _ => None,
    };
    GradleFacts {
        folder,
        version,
        host,
        downloaded,
        host_resolves,
        settings,
    }
}

/// Whether `host` has an address, giving up after a few seconds as "no".
async fn resolves(host: String, cx: &mut AsyncWindowContext) -> bool {
    let (sender, receiver) = futures::channel::oneshot::channel();
    // Name lookup blocks, so it runs on its own thread rather than an executor's.
    std::thread::spawn(move || {
        use std::net::ToSocketAddrs as _;
        let found = (host.as_str(), 443)
            .to_socket_addrs()
            .map(|mut addresses| addresses.next().is_some())
            .unwrap_or(false);
        sender.send(found).ok();
    });
    let timeout = cx.background_executor().timer(Duration::from_secs(5));
    match futures::future::select(receiver, timeout).await {
        futures::future::Either::Left((Ok(found), _)) => found,
        _ => false,
    }
}

/// What the server reports working on, like "Importing Gradle project(s) 40%".
fn busy_work(
    lsp_store: &Entity<project::LspStore>,
    server_id: language::LanguageServerId,
    cx: &gpui::App,
) -> Vec<String> {
    lsp_store
        .read(cx)
        .language_server_statuses()
        .find(|(id, _)| *id == server_id)
        .map(|(_, status)| {
            status
                .pending_work
                .values()
                .filter_map(|work| {
                    let mut text = [work.title.as_deref(), work.message.as_deref()]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(": ");
                    if let Some(percentage) = work.percentage {
                        text.push_str(&format!(" {percentage}%"));
                    }
                    (!text.trim().is_empty()).then_some(text)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Maven and Gradle files in the buffer's folder and each folder above it, within its worktree.
fn build_files_above(project: &Entity<Project>, buffer: &Buffer, cx: &gpui::App) -> Vec<String> {
    const NAMES: &[&str] = &[
        "pom.xml",
        "build.gradle",
        "build.gradle.kts",
        "settings.gradle",
        "settings.gradle.kts",
    ];
    let Some(file) = buffer.file() else {
        return Vec::new();
    };
    let Some(worktree) = project.read(cx).worktree_for_id(file.worktree_id(cx), cx) else {
        return Vec::new();
    };
    let worktree = worktree.read(cx);
    let mut found = Vec::new();
    let mut folder = file.path().parent();
    while let Some(dir) = folder {
        for name in NAMES {
            if let Ok(name) = util::rel_path::RelPath::from_unix_str(name) {
                let path = dir.join(name);
                if worktree.entry_for_path(&path).is_some() {
                    found.push(path.as_unix_str().to_string());
                }
            }
        }
        folder = dir.parent();
    }
    found
}

fn contains(range: &lsp::Range, position: lsp::Position) -> bool {
    range.start <= position && position <= range.end
}

/// How many symbols the response has, and the innermost one whose range holds `position`.
fn symbols_around(
    response: Option<lsp::DocumentSymbolResponse>,
    position: lsp::Position,
) -> (usize, Option<SymbolAtCursor>) {
    match response {
        None => (0, None),
        Some(lsp::DocumentSymbolResponse::Flat(symbols)) => {
            let around = symbols
                .iter()
                .filter(|symbol| contains(&symbol.location.range, position))
                .min_by_key(|symbol| {
                    let range = symbol.location.range;
                    (range.end.line - range.start.line, range.end.character)
                })
                .map(|symbol| SymbolAtCursor {
                    name: symbol.name.clone(),
                    // A flat list has no name ranges; it can't tell name from body.
                    on_name: true,
                });
            (symbols.len(), around)
        }
        Some(lsp::DocumentSymbolResponse::Nested(symbols)) => {
            fn walk(
                symbols: &[lsp::DocumentSymbol],
                position: lsp::Position,
                count: &mut usize,
                around: &mut Option<SymbolAtCursor>,
            ) {
                for symbol in symbols {
                    *count += 1;
                    if contains(&symbol.range, position) {
                        *around = Some(SymbolAtCursor {
                            name: symbol.name.clone(),
                            on_name: contains(&symbol.selection_range, position),
                        });
                    }
                    walk(
                        symbol.children.as_deref().unwrap_or_default(),
                        position,
                        count,
                        around,
                    );
                }
            }
            let mut count = 0;
            let mut around = None;
            walk(&symbols, position, &mut count, &mut around);
            (count, around)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = "!SESSION 2026-12-01 09:00:00.000 ---
!ENTRY org.eclipse.jdt.ls.core 4 0 2026-12-01 09:00:05.000
!MESSAGE An old error from a previous session

!SESSION 2026-12-04 10:00:00.000 ---
!ENTRY org.eclipse.jdt.ls.core 1 0 2026-12-04 10:00:01.000
!MESSAGE Importers: GradleProjectImporter, MavenProjectImporter
!ENTRY org.eclipse.jdt.ls.core 4 0 2026-12-04 10:00:40.000
!MESSAGE Could not resolve com.coupang:cls-commons:4.2.0. Received status code 401 from server: Unauthorized
!STACK 0
org.gradle.internal.resolve.ModuleVersionResolveException: Could not resolve
	at org.gradle.Foo.bar(Foo.java:1)
!ENTRY org.eclipse.jdt.ls.core 2 0 2026-12-04 10:00:41.000
!MESSAGE Synchronization problems: 1
!ENTRY org.eclipse.jdt.ls.core 1 0 2026-12-04 10:00:42.000
!MESSAGE >> initialization job finished
";

    #[test]
    fn reads_the_latest_session_of_jdtls_log() {
        let log = parse_jdtls_log(LOG);
        assert!(log.import_finished);
        assert_eq!(log.projects_imported, 0);
        assert_eq!(
            log.problems,
            [
                "Could not resolve com.coupang:cls-commons:4.2.0. Received status code 401 from server: Unauthorized (caused by org.gradle.internal.resolve.ModuleVersionResolveException: Could not resolve)",
                "Synchronization problems: 1"
            ]
        );
        let imported = parse_jdtls_log(
            "!SESSION x\n!ENTRY a 1 0 t\n!MESSAGE Progressive import: reporting 2 new project(s)\n!ENTRY a 1 0 t\n!MESSAGE Progressive import: reporting 1 new project(s)\n",
        );
        assert_eq!(imported.projects_imported, 3);
        assert!(!imported.import_finished);
        assert!(imported.problems.is_empty());
    }

    #[test]
    fn reads_which_gradle_the_wrapper_wants_and_from_where() {
        assert_eq!(
            parse_wrapper(
                "distributionBase=GRADLE_USER_HOME\ndistributionUrl=https\\://nexus.example.com/gradle/gradle-8.7-bin.zip\n"
            ),
            (
                Some("8.7".to_string()),
                Some("nexus.example.com".to_string())
            )
        );
        assert_eq!(
            parse_wrapper(
                "distributionUrl=https\\://services.gradle.org/distributions/gradle-8.10.1-all.zip"
            ),
            (
                Some("8.10.1".to_string()),
                Some("services.gradle.org".to_string())
            )
        );
        assert_eq!(parse_wrapper("# nothing here"), (None, None));
        assert_eq!(
            gradle_setting_names(
                "systemProp.https.proxyHost=proxy.corp\nsystemProp.https.proxyPassword=secret\norg.gradle.jvmargs=-Xmx2g\nnexusUrl=https://nexus\n# comment\n"
            ),
            [
                "systemProp.https.proxyHost",
                "systemProp.https.proxyPassword",
                "nexusUrl"
            ]
        );
    }

    #[test]
    fn says_when_java_cant_get_the_projects_gradle() {
        let mut server = java_server();
        server.modules = Some(Vec::new());
        server.outside_modules = Some(true);
        // jdtls says nothing at all: no progress, no error.
        server.log = Some(JdtlsLog {
            import_finished: true,
            ..JdtlsLog::default()
        });
        let mut facts = facts(Some(server));
        facts.build_files = vec!["coushipper/build.gradle".into()];
        facts.gradle = Some(GradleFacts {
            folder: "coushipper".into(),
            version: Some("8.7".into()),
            host: Some("nexus.example.com".into()),
            downloaded: false,
            host_resolves: Some(false),
            settings: vec!["systemProp.https.proxyHost".into()],
        });
        let outcome = verdict(&facts);
        assert_eq!(outcome.title, "Java can't download the project's Gradle");
        assert!(outcome.why.contains("nexus.example.com"), "{}", outcome.why);
        assert!(outcome.why.contains("8.7"), "{}", outcome.why);

        let gradle = facts.gradle.as_mut().expect("gradle");
        gradle.host_resolves = Some(true);
        let outcome = verdict(&facts);
        assert_eq!(outcome.title, "The project's Gradle isn't downloaded yet");
        assert!(
            outcome.fix.contains("./gradlew --version"),
            "{}",
            outcome.fix
        );
        assert!(outcome.fix.contains("coushipper"), "{}", outcome.fix);

        // Downloaded, and still nothing: back to the stale workspace.
        facts.gradle.as_mut().expect("gradle").downloaded = true;
        assert_eq!(verdict(&facts).title, "Java didn't import the build");

        let text = report(&facts, &verdict(&facts), "0.1.21-alpha.1");
        for expected in [
            "| Gradle wrapper | 8.7 from nexus.example.com, in `coushipper` |",
            "| Gradle downloaded | yes |",
            "| Gradle settings in ~/.gradle/gradle.properties | systemProp.https.proxyHost |",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
        }
    }

    #[test]
    fn a_log_error_keeps_its_root_cause() {
        let log = parse_jdtls_log(
            "!SESSION x
!ENTRY org.eclipse.jdt.ls.core 4 0 t
!MESSAGE Synchronize Gradle projects with workspace failed due to an error connecting to the Gradle build.
!STACK 0
org.gradle.tooling.GradleConnectionException: Could not install Gradle distribution from 'https://nexus.example/gradle-8.5-bin.zip'.
	at org.gradle.Foo.bar(Foo.java:1)
Caused by: java.net.UnknownHostException: nexus.example
	at java.base/java.net.Inet6AddressImpl.lookupAllHostAddr(Native Method)
!ENTRY org.eclipse.jdt.ls.core 1 0 t
!MESSAGE Progressive import: reporting 1 new project(s)
",
        );
        assert_eq!(
            log.problems,
            [
                "Synchronize Gradle projects with workspace failed due to an error connecting to the Gradle build. (caused by java.net.UnknownHostException: nexus.example)"
            ]
        );
        // Nothing loaded and an import error: the build couldn't be imported, even though the
        // log counted a project.
        let mut server = java_server();
        server.modules = Some(Vec::new());
        server.outside_modules = Some(true);
        server.log = Some(log);
        let outcome = verdict(&facts(Some(server)));
        assert_eq!(outcome.title, "Java couldn't import the build");
        assert!(
            outcome.why.contains("UnknownHostException: nexus.example"),
            "{}",
            outcome.why
        );
    }

    #[test]
    fn says_why_java_loaded_no_module() {
        let mut server = java_server();
        server.modules = Some(Vec::new());
        server.outside_modules = Some(true);

        let mut busy = server.clone();
        busy.busy = vec!["Importing Gradle project(s) 40%".into()];
        let outcome = verdict(&facts(Some(busy)));
        assert_eq!(outcome.title, "Java is still loading the project");
        assert!(outcome.why.contains("Importing Gradle project(s) 40%"));

        let mut failed = server.clone();
        failed.log = Some(parse_jdtls_log(LOG));
        let outcome = verdict(&facts(Some(failed)));
        assert_eq!(outcome.title, "Java couldn't import the build");
        assert!(
            outcome.why.contains("401 from server: Unauthorized"),
            "{}",
            outcome.why
        );

        let mut no_build = server;
        no_build.log = Some(JdtlsLog {
            import_finished: true,
            ..JdtlsLog::default()
        });
        let mut no_build_facts = facts(Some(no_build));
        assert_eq!(
            verdict(&no_build_facts).title,
            "Java found no build for this file"
        );

        no_build_facts.build_files = vec!["coushipper/build.gradle".into()];
        let outcome = verdict(&no_build_facts);
        assert_eq!(outcome.title, "Java didn't import the build");
        assert!(outcome.why.contains("coushipper/build.gradle"));
        assert!(outcome.fix.contains("/Users/me/Library/Caches/jdtls-abc"));
    }

    fn java_server() -> ServerFacts {
        ServerFacts {
            name: "jdtls".into(),
            version: Some("1.63.0".into()),
            workspace_folder: Some("/Users/me/Library/Caches/jdtls-abc".into()),
            offers_call_hierarchy: true,
            call_hierarchy: Probe::Answered(Vec::new()),
            definitions: Probe::Answered(0),
            hover: Probe::Answered(false),
            symbols: Probe::Answered((12, None)),
            modules: Some(vec!["core".into(), "web".into()]),
            outside_modules: Some(false),
            busy: Vec::new(),
            log: None,
        }
    }

    fn facts(server: Option<ServerFacts>) -> Facts {
        Facts {
            language: "Java".into(),
            file: "api/src/main/java/app/Shipments.java".into(),
            line: 64,
            column: 56,
            sent_position: (63, 55),
            word: "getShipment".into(),
            errors_in_file: 0,
            server,
            photon_found: Probe::Answered(0),
            build_error: None,
            build_files: Vec::new(),
            gradle: None,
            java_versions: Vec::new(),
        }
    }

    fn title(facts: &Facts) -> String {
        verdict(facts).title
    }

    #[test]
    fn names_each_root_cause() {
        assert_eq!(
            title(&facts(None)),
            "No language server is running for this Java file"
        );

        let mut server = java_server();
        server.offers_call_hierarchy = false;
        assert_eq!(
            title(&facts(Some(server))),
            "jdtls doesn't offer call hierarchy"
        );

        let mut server = java_server();
        server.call_hierarchy = Probe::TimedOut;
        assert_eq!(title(&facts(Some(server))), "jdtls didn't answer");

        let mut server = java_server();
        server.call_hierarchy = Probe::Failed("Internal error".into());
        assert_eq!(title(&facts(Some(server))), "jdtls answered with an error");

        let mut server = java_server();
        server.call_hierarchy = Probe::Answered(vec!["getShipment(long)".into()]);
        assert_eq!(
            title(&facts(Some(server.clone()))),
            "Photon dropped the language server's answer"
        );
        let mut found = facts(Some(server));
        found.photon_found = Probe::Answered(1);
        assert_eq!(title(&found), "Call hierarchy works here");

        let mut broken = facts(Some(java_server()));
        broken.build_error = Some(("pom.xml".into(), "Non-resolvable parent POM".into()));
        assert_eq!(title(&broken), "Java couldn't load this project's build");

        let mut server = java_server();
        server.outside_modules = Some(true);
        let outcome = verdict(&facts(Some(server)));
        assert_eq!(outcome.title, "Java hasn't loaded this file's module");
        assert!(outcome.why.contains("core, web"), "{}", outcome.why);

        let mut server = java_server();
        server.symbols = Probe::Answered((0, None));
        assert_eq!(
            title(&facts(Some(server))),
            "jdtls sees no code in this file"
        );

        let mut server = java_server();
        server.symbols = Probe::Answered((
            12,
            Some(SymbolAtCursor {
                name: "getShipment(long)".into(),
                on_name: true,
            }),
        ));
        let outcome = verdict(&facts(Some(server)));
        assert_eq!(
            outcome.title,
            "jdtls knows `getShipment(long)` but returns no call hierarchy for it"
        );
        assert!(
            outcome.fix.contains("/Users/me/Library/Caches/jdtls-abc"),
            "{}",
            outcome.fix
        );

        let mut server = java_server();
        server.symbols = Probe::Answered((
            12,
            Some(SymbolAtCursor {
                name: "getShipment(long)".into(),
                on_name: false,
            }),
        ));
        assert_eq!(
            title(&facts(Some(server))),
            "The cursor isn't on a function's name"
        );

        assert_eq!(
            title(&facts(Some(java_server()))),
            "jdtls returns nothing at this spot"
        );
    }

    #[test]
    fn the_report_shows_every_check_and_a_prompt_to_share() {
        let facts = facts(Some(java_server()));
        let text = report(&facts, &verdict(&facts), "0.1.19-alpha.1");
        for expected in [
            "**jdtls returns nothing at this spot**",
            "| File | `api/src/main/java/app/Shipments.java`, line 64, column 56, on `getShipment` |",
            "| Position sent to the server | line 63, character 55 (zero-based, UTF-16) |",
            "| Call hierarchy, as Photon showed it | 0 found |",
            "| Language server | jdtls 1.63.0 |",
            "| Call hierarchy, asked directly | nothing |",
            "| Modules loaded | core, web |",
            "| File in a loaded module | yes |",
            "| Build errors | none |",
            "| Server is working on | nothing |",
            "| Build files above this file | none |",
            "Photon 0.1.19-alpha.1",
            "What's the root cause",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
        }
    }

    #[test]
    fn finds_the_symbol_around_the_cursor_and_whether_its_on_the_name() {
        #[allow(deprecated)]
        let method = lsp::DocumentSymbol {
            name: "getShipment(long)".into(),
            detail: None,
            kind: lsp::SymbolKind::METHOD,
            tags: None,
            deprecated: None,
            range: lsp::Range::new(lsp::Position::new(63, 4), lsp::Position::new(70, 5)),
            selection_range: lsp::Range::new(
                lsp::Position::new(63, 48),
                lsp::Position::new(63, 59),
            ),
            children: None,
        };
        #[allow(deprecated)]
        let class = lsp::DocumentSymbol {
            name: "Shipments".into(),
            detail: None,
            kind: lsp::SymbolKind::CLASS,
            tags: None,
            deprecated: None,
            range: lsp::Range::new(lsp::Position::new(10, 0), lsp::Position::new(200, 1)),
            selection_range: lsp::Range::new(
                lsp::Position::new(10, 13),
                lsp::Position::new(10, 22),
            ),
            children: Some(vec![method]),
        };
        let response = || Some(lsp::DocumentSymbolResponse::Nested(vec![class.clone()]));
        assert_eq!(
            symbols_around(response(), lsp::Position::new(63, 55)),
            (
                2,
                Some(SymbolAtCursor {
                    name: "getShipment(long)".into(),
                    on_name: true
                })
            )
        );
        assert_eq!(
            symbols_around(response(), lsp::Position::new(66, 10)),
            (
                2,
                Some(SymbolAtCursor {
                    name: "getShipment(long)".into(),
                    on_name: false
                })
            )
        );
        assert_eq!(symbols_around(None, lsp::Position::new(0, 0)), (0, None));
    }
}
