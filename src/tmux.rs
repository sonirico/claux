//! Thin wrapper over the tmux CLI. claux never owns state: tmux window
//! options written by Claude Code hooks (@agent_state, @agent_ctx) are the
//! single source of truth, and this module only reads and acts on them.

use anyhow::{Context, Result, bail};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AgentState {
    Waiting,
    Error,
    Working,
    Compacting,
    Done,
    Idle,
    None,
}

impl AgentState {
    fn parse(s: &str) -> Self {
        match s {
            "waiting" => Self::Waiting,
            "error" => Self::Error,
            "working" => Self::Working,
            "compacting" => Self::Compacting,
            "done" => Self::Done,
            "idle" => Self::Idle,
            _ => Self::None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Error => "error",
            Self::Working => "working",
            Self::Compacting => "compacting",
            Self::Done => "done",
            Self::Idle => "idle",
            Self::None => "",
        }
    }

    /// Four-column label for a narrow list panel, where the icon already
    /// carries the state in colour and shape and the full word does not fit.
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Waiting => "wait",
            Self::Error => "err",
            Self::Working => "work",
            Self::Compacting => "comp",
            Self::Done => "done",
            Self::Idle => "idle",
            Self::None => "",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Window {
    pub target: String,
    pub session: String,
    pub index: u32,
    pub name: String,
    pub dir: String,
    pub state: AgentState,
    pub ctx: Option<String>,
    /// The agent's pane `%<id>` (e.g. `%3`): the hook-owned `@agent_pane`
    /// window option when it names a live pane of the window, the active
    /// pane otherwise. Stable across resizes and renames. Needed to match
    /// control-mode `%output %<pane-id>` events to the window they belong
    /// to, and the target of every pane-level command (capture, send-keys).
    pub pane_id: String,
    /// Real size of the agent's pane, used by mosaic cells to size their
    /// vt100 parser (the mosaic never resizes real panes)
    pub pane_cols: u16,
    /// Real size of the agent's pane, used by mosaic cells to size their
    /// vt100 parser (the mosaic never resizes real panes)
    pub pane_rows: u16,
    /// Path to the Claude Code transcript backing this window, published by
    /// the hook-owned `@agent_transcript` window option; `None` when unset.
    pub transcript: Option<String>,
    /// Epoch seconds of the window's last activity (tmux #{window_activity});
    /// 0 when unavailable. Used for stuck detection: a working agent whose
    /// pane has been silent too long.
    pub activity: u64,
    /// Lineage tag published by whatever spawned this window (e.g. clauding's
    /// `CLAUDING_TASK_ID`) via the hook-owned `@agent_group` window option.
    /// `None` when unset; claux stays agnostic of what the tag means.
    pub group: Option<String>,
    /// tmux window id `@<id>` (e.g. `@3`): unlike the agent's pane, fixed
    /// for the window's whole life.
    pub window_id: String,
    /// Window id of the window this one was forked from (`f`), published as
    /// the `@agent_parent` window option. The tree view nests it there.
    pub parent: Option<String>,
    /// Epoch seconds since the agent finished or started waiting while
    /// nobody was looking, from the hook-owned `@agent_unread` window option.
    /// Cleared when the window is visited; `None` means read.
    pub unread: Option<u64>,
}

fn tmux(args: &[&str]) -> Result<String> {
    let out = Command::new("tmux")
        .args(args)
        .output()
        .context("failed to spawn tmux")?;
    if !out.status.success() {
        bail!(
            "tmux {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// One line of `list-panes -a`: the window as seen from one of its panes.
struct PaneLine {
    window: Window,
    /// This pane is the one `@agent_pane` names.
    is_agent: bool,
    is_active: bool,
}

/// Shells left behind when the agent process exits without its SessionEnd
/// hook firing (killed, crashed): the window's state is stale.
const SHELLS: [&str; 6] = ["sh", "bash", "zsh", "fish", "dash", "ksh"];

pub fn list_windows() -> Result<Vec<Window>> {
    let fmt = "#{session_name}\t#{window_index}\t#{@agent_state}\t#{window_name}\t#{b:pane_current_path}\t#{@agent_ctx}\t#{pane_id}\t#{pane_width}\t#{pane_height}\t#{@agent_transcript}\t#{window_activity}\t#{@agent_group}\t#{@agent_parent}\t#{@agent_pane}\t#{pane_active}\t#{pane_current_command}\t#{window_id}\t#{@agent_unread}";
    let out = tmux(&["list-panes", "-a", "-F", fmt])?;
    Ok(agent_panes(out.lines().filter_map(parse_line).collect()))
}

/// Sorts windows by urgency, then session and index: the default flat view.
pub fn sort_by_urgency(windows: &mut [Window]) {
    windows.sort_by(|a, b| (a.state, &a.session, a.index).cmp(&(b.state, &b.session, b.index)));
}

/// One window per tmux window: its `@agent_pane` line, or its active pane's
/// when `@agent_pane` is unset or names a pane no longer in the window.
fn agent_panes(lines: Vec<PaneLine>) -> Vec<Window> {
    let has_agent = |target: &str| {
        lines
            .iter()
            .any(|l| l.is_agent && l.window.target == target)
    };
    lines
        .iter()
        .filter(|l| l.is_agent || (l.is_active && !has_agent(&l.window.target)))
        .map(|l| l.window.clone())
        .collect()
}

fn parse_line(line: &str) -> Option<PaneLine> {
    let mut f = line.split('\t');
    let session = f.next()?.to_string();
    let index: u32 = f.next()?.parse().ok()?;
    let mut state = AgentState::parse(f.next()?);
    let name = f.next()?.to_string();
    let dir = f.next()?.to_string();
    let ctx = f.next().filter(|s| !s.is_empty()).map(str::to_string);
    let pane_id = f.next()?.to_string();
    let pane_cols: u16 = f.next()?.parse().ok()?;
    let pane_rows: u16 = f.next()?.parse().ok()?;
    let transcript = f.next().filter(|s| !s.is_empty()).map(str::to_string);
    let activity: u64 = f.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let group = f.next().filter(|s| !s.is_empty()).map(str::to_string);
    let parent = f.next().filter(|s| !s.is_empty()).map(str::to_string);
    let is_agent = f.next() == Some(pane_id.as_str());
    let is_active = f.next().is_none_or(|s| s == "1");
    let command = f.next().unwrap_or("");
    let window_id = f.next().unwrap_or("").to_string();
    let unread = f.next().and_then(|s| s.parse().ok());
    if is_agent && state != AgentState::None && SHELLS.contains(&command) {
        state = AgentState::Idle;
    }
    let window = Window {
        target: format!("{session}:{index}"),
        session,
        index,
        name,
        dir,
        state,
        ctx,
        pane_id,
        pane_cols,
        pane_rows,
        transcript,
        activity,
        group,
        window_id,
        parent,
        unread,
    };
    Some(PaneLine {
        window,
        is_agent,
        is_active,
    })
}

impl Window {
    /// Node of the console's tree view this window hangs from: its
    /// `@agent_group` tag when a spawner set one, its tmux session otherwise.
    pub fn tree_key(&self) -> &str {
        self.group.as_deref().unwrap_or(&self.session)
    }
}

/// Reorders windows so those sharing a `tree_key` sit together, clusters
/// ordered by their most urgent member, and members within a cluster keeping
/// their urgency order. Used by the console's tree toggle; the default flat
/// view stays sorted purely by urgency (see `sort_by_urgency`).
pub fn sort_grouped(windows: &mut [Window]) {
    use std::collections::HashMap;
    let mut best: HashMap<String, (AgentState, usize)> = HashMap::new();
    for (i, w) in windows.iter().enumerate() {
        best.entry(w.tree_key().to_string())
            .and_modify(|b| *b = (*b).min((w.state, i)))
            .or_insert((w.state, i));
    }
    windows.sort_by(|a, b| {
        (best[a.tree_key()], a.tree_key())
            .cmp(&(best[b.tree_key()], b.tree_key()))
            .then((a.state, &a.session, a.index).cmp(&(b.state, &b.session, b.index)))
    });
}

/// Visible content of the pane, with ANSI colors.
pub fn capture(target: &str) -> Result<String> {
    tmux(&["capture-pane", "-ep", "-t", target])
}

/// Snapshot of the pane's current screen (not history), ANSI escapes kept,
/// joined with \r\n so a `vt100::Parser` treats each captured line as a
/// fresh line instead of wrapping them into one another. Used to seed the
/// control-mode parser before applying `%output` deltas, so entering focus
/// does not show a blank screen until the next keystroke.
pub fn capture_screen_raw(target: &str) -> Result<String> {
    let raw = tmux(&["capture-pane", "-e", "-q", "-p", "-t", target])?;
    Ok(raw.replace('\n', "\r\n"))
}

/// True when running inside a tmux client (popup, pane, ...).
pub fn inside_tmux() -> bool {
    std::env::var_os("TMUX").is_some()
}

/// Switch the attached client to the window. Works from inside a popup:
/// switch-client retargets the client the popup belongs to.
pub fn jump(window: &Window) -> Result<()> {
    tmux(&["switch-client", "-t", &window.session])?;
    tmux(&["select-window", "-t", &window.target])?;
    Ok(())
}

/// Retarget the attached client to a session (inside tmux only).
pub fn switch(session: &str) -> Result<()> {
    tmux(&["switch-client", "-t", session])?;
    Ok(())
}

/// Attach this terminal to the window and BLOCK until the client detaches
/// (prefix+d) or the session dies, calling `tick` every `every` meanwhile.
/// For running claux outside tmux: the caller must have released the
/// terminal (raw mode, alternate screen) before calling, and restores it
/// after.
pub fn attach(session: &str, target: &str, every: Duration, mut tick: impl FnMut()) -> Result<()> {
    tmux(&["select-window", "-t", target])?;
    let mut child = Command::new("tmux")
        .args(["attach-session", "-t", session])
        .spawn()
        .context("failed to spawn tmux attach")?;
    // Check the child often so a detach drops back to claux at once, but
    // only run the (slower) tick every `every`.
    let mut last_tick = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if last_tick.elapsed() >= every {
            tick();
            last_tick = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    if !status.success() {
        bail!("tmux attach-session -t {session} exited with {status}");
    }
    Ok(())
}

pub fn kill(target: &str) -> Result<()> {
    tmux(&["kill-window", "-t", target])?;
    Ok(())
}

/// Type a line into the window's active pane without attaching: literal
/// text first, then Enter. Empty text sends just Enter (accept a default).
/// Show `msg` in the status line of every attached tmux client.
pub fn display_message(msg: &str) -> Result<()> {
    for client in tmux(&["list-clients", "-F", "#{client_name}"])?.lines() {
        tmux(&["display-message", "-c", client, msg])?;
    }
    Ok(())
}

pub fn send_line(target: &str, text: &str) -> Result<()> {
    if !text.is_empty() {
        tmux(&["send-keys", "-l", "-t", target, text])?;
    }
    tmux(&["send-keys", "-t", target, "Enter"])?;
    Ok(())
}

/// Forward one key press to the pane. `key` is a crossterm key event;
/// literal printable chars go through send-keys -l, everything else is
/// translated to a tmux key-string name (see `key_args`). Keys that do not
/// map cleanly are silently dropped.
pub fn send_key(target: &str, key: KeyEvent) -> Result<()> {
    let Some(args) = key_args(key) else {
        return Ok(());
    };
    let mut full = vec![
        "send-keys".to_string(),
        "-t".to_string(),
        target.to_string(),
    ];
    full.extend(args);
    let refs: Vec<&str> = full.iter().map(String::as_str).collect();
    tmux(&refs)?;
    Ok(())
}

/// Translate a crossterm KeyEvent into the trailing arguments for
/// `tmux send-keys -t <target> <...>`. Returns `None` for keys with no
/// clean tmux equivalent (spike scope).
fn key_args(key: KeyEvent) -> Option<Vec<String>> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    match key.code {
        KeyCode::Char(' ') if ctrl => {
            Some(vec![if alt { "C-M-Space" } else { "C-Space" }.to_string()])
        }
        KeyCode::Char(c) if !ctrl && !alt => {
            Some(vec!["-l".to_string(), "--".to_string(), c.to_string()])
        }
        KeyCode::Char(c) => {
            let lower = c.to_ascii_lowercase();
            Some(vec![modified_name(&lower.to_string(), ctrl, alt)])
        }
        KeyCode::Enter => Some(vec![modified_name("Enter", ctrl, alt)]),
        KeyCode::Backspace => Some(vec![modified_name("BSpace", ctrl, alt)]),
        KeyCode::Tab => Some(vec![modified_name("Tab", ctrl, alt)]),
        KeyCode::BackTab => Some(vec![modified_name("BTab", ctrl, alt)]),
        KeyCode::Esc => Some(vec![modified_name("Escape", ctrl, alt)]),
        KeyCode::Up => Some(vec![modified_name("Up", ctrl, alt)]),
        KeyCode::Down => Some(vec![modified_name("Down", ctrl, alt)]),
        KeyCode::Left => Some(vec![modified_name("Left", ctrl, alt)]),
        KeyCode::Right => Some(vec![modified_name("Right", ctrl, alt)]),
        KeyCode::Home => Some(vec![modified_name("Home", ctrl, alt)]),
        KeyCode::End => Some(vec![modified_name("End", ctrl, alt)]),
        KeyCode::PageUp => Some(vec![modified_name("PPage", ctrl, alt)]),
        KeyCode::PageDown => Some(vec![modified_name("NPage", ctrl, alt)]),
        KeyCode::Delete => Some(vec![modified_name("DC", ctrl, alt)]),
        KeyCode::Insert => Some(vec![modified_name("IC", ctrl, alt)]),
        KeyCode::F(n) if (1..=12).contains(&n) => {
            Some(vec![modified_name(&format!("F{n}"), ctrl, alt)])
        }
        _ => None,
    }
}

fn modified_name(base: &str, ctrl: bool, alt: bool) -> String {
    match (ctrl, alt) {
        (true, true) => format!("C-M-{base}"),
        (true, false) => format!("C-{base}"),
        (false, true) => format!("M-{base}"),
        (false, false) => base.to_string(),
    }
}

/// New window in the given session at the given directory. Returns the new
/// window's target (`session:index`); does not switch or focus anything.
pub fn new_window(session: &str, dir_of: &str) -> Result<String> {
    let dir = tmux(&[
        "display-message",
        "-p",
        "-t",
        dir_of,
        "#{pane_current_path}",
    ])?;
    let target = tmux(&[
        "new-window",
        "-t",
        &format!("{session}:"),
        "-c",
        dir.trim(),
        "-P",
        "-F",
        "#{session_name}:#{window_index}",
    ])?;
    Ok(target.trim().to_string())
}

/// New window beside `src` named `name`: same directory, same
/// `@agent_group`, `@agent_parent` pointing back at `src` so the tree view
/// nests it. Returns the new window's target like `new_window`.
fn child_window(src: &Window, name: &str) -> Result<String> {
    let target = new_window(&src.session, &src.target)?;
    tmux(&["rename-window", "-t", &target, name])?;
    if let Some(group) = &src.group {
        tmux(&["set-window-option", "-t", &target, "@agent_group", group])?;
    }
    tmux(&[
        "set-window-option",
        "-t",
        &target,
        "@agent_parent",
        &src.window_id,
    ])?;
    Ok(target)
}

/// Child window of `src` running a fork of its Claude session, named
/// `name~fork`. The fork gets its own session id, so the original keeps
/// going untouched. With `worktree` Claude Code also gives the fork its own
/// git worktree (`claude -w`), cut from the parent's HEAD; claux itself
/// still never touches git.
pub fn fork_window(src: &Window, worktree: bool) -> Result<String> {
    let Some(id) = src.transcript.as_deref().and_then(session_id) else {
        bail!(
            "no transcript to fork in {} (W opens a fresh worktree)",
            src.target
        );
    };
    let name = format!("{}~fork", src.name);
    let target = child_window(src, &name)?;
    let mut cmd = format!("claude --resume {id} --fork-session");
    if worktree {
        cmd.push_str(&format!(" -w {}", worktree_name(&name, &target)?));
    }
    send_line(&target, &cmd)?;
    Ok(target)
}

/// Child window of `src` running a fresh Claude session in its own git
/// worktree (`claude -w`), named `name~wt`, waiting for the first prompt.
pub fn worktree_window(src: &Window) -> Result<String> {
    let name = format!("{}~wt", src.name);
    let target = child_window(src, &name)?;
    send_line(
        &target,
        &format!("claude -w {}", worktree_name(&name, &target)?),
    )?;
    Ok(target)
}

/// `claude -w` turns the name into a branch (`worktree-<name>`), so keep it
/// to safe characters; the window id keeps two worktrees of one window apart.
fn worktree_name(window: &str, target: &str) -> Result<String> {
    let id = tmux(&["display-message", "-p", "-t", target, "#{window_id}"])?;
    Ok(branch_safe(window, &id))
}

fn branch_safe(window: &str, window_id: &str) -> String {
    let base: String = window
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!(
        "{}-{}",
        base.trim_matches('-'),
        window_id.trim().trim_start_matches('@')
    )
}

/// Claude Code names each transcript `<session-id>.jsonl`.
fn session_id(transcript: &str) -> Option<&str> {
    std::path::Path::new(transcript)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::{AgentState, agent_panes, branch_safe, key_args, parse_line, session_id};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn args(code: KeyCode, mods: KeyModifiers) -> Option<Vec<String>> {
        key_args(KeyEvent::new(code, mods))
    }

    #[test]
    fn plain_char() {
        assert_eq!(
            args(KeyCode::Char('a'), KeyModifiers::NONE),
            Some(vec!["-l".to_string(), "--".to_string(), "a".to_string()])
        );
    }

    #[test]
    fn shifted_char_is_literal() {
        assert_eq!(
            args(KeyCode::Char('A'), KeyModifiers::SHIFT),
            Some(vec!["-l".to_string(), "--".to_string(), "A".to_string()])
        );
    }

    #[test]
    fn ctrl_char() {
        assert_eq!(
            args(KeyCode::Char('c'), KeyModifiers::CONTROL),
            Some(vec!["C-c".to_string()])
        );
    }

    #[test]
    fn alt_char() {
        assert_eq!(
            args(KeyCode::Char('x'), KeyModifiers::ALT),
            Some(vec!["M-x".to_string()])
        );
    }

    #[test]
    fn enter() {
        assert_eq!(
            args(KeyCode::Enter, KeyModifiers::NONE),
            Some(vec!["Enter".to_string()])
        );
    }

    #[test]
    fn esc() {
        assert_eq!(
            args(KeyCode::Esc, KeyModifiers::NONE),
            Some(vec!["Escape".to_string()])
        );
    }

    #[test]
    fn up() {
        assert_eq!(
            args(KeyCode::Up, KeyModifiers::NONE),
            Some(vec!["Up".to_string()])
        );
    }

    #[test]
    fn page_down() {
        assert_eq!(
            args(KeyCode::PageDown, KeyModifiers::NONE),
            Some(vec!["NPage".to_string()])
        );
    }

    #[test]
    fn f5() {
        assert_eq!(
            args(KeyCode::F(5), KeyModifiers::NONE),
            Some(vec!["F5".to_string()])
        );
    }

    #[test]
    fn ctrl_up() {
        assert_eq!(
            args(KeyCode::Up, KeyModifiers::CONTROL),
            Some(vec!["C-Up".to_string()])
        );
    }

    #[test]
    fn session_id_is_transcript_stem() {
        assert_eq!(
            session_id("/home/u/.claude/projects/p/03cc778c-6175.jsonl"),
            Some("03cc778c-6175")
        );
    }

    #[test]
    fn session_id_of_empty_path_is_none() {
        assert_eq!(session_id(""), None);
    }

    #[test]
    fn parse_line_full_fields() {
        let line = "sess\t0\twaiting\twin\t/tmp\tctxval\t%3\t80\t24\t/tmp/transcript.jsonl\t1700000000\tgrp1\t@1\t%3\t1\tclaude\t@0";
        let window = parse_line(line).unwrap().window;
        assert_eq!(window.target, "sess:0");
        assert_eq!(window.pane_id, "%3");
        assert_eq!(window.pane_cols, 80);
        assert_eq!(window.pane_rows, 24);
        assert_eq!(window.transcript, Some("/tmp/transcript.jsonl".to_string()));
        assert_eq!(window.activity, 1700000000);
        assert_eq!(window.group, Some("grp1".to_string()));
        assert_eq!(window.parent, Some("@1".to_string()));
        assert_eq!(window.window_id, "@0");
    }

    #[test]
    fn parse_line_unread_since() {
        let line = "sess\t0\tdone\twin\t/tmp\t\t%3\t80\t24\t\t0\t\t\t%3\t1\tclaude\t@0\t1700000100";
        let window = parse_line(line).unwrap().window;
        assert_eq!(window.unread, Some(1700000100));
    }

    #[test]
    fn parse_line_without_unread_is_read() {
        let line = "sess\t0\tdone\twin\t/tmp\t\t%3\t80\t24\t\t0\t\t\t%3\t1\tclaude\t@0\t";
        let window = parse_line(line).unwrap().window;
        assert_eq!(window.unread, None);
    }

    #[test]
    fn parse_line_missing_activity_is_zero() {
        let line = "sess\t0\twaiting\twin\t/tmp\tctxval\t%3\t80\t24\t/tmp/transcript.jsonl";
        let window = parse_line(line).unwrap().window;
        assert_eq!(window.activity, 0);
    }

    #[test]
    fn parse_line_bad_size_is_none() {
        let line = "sess\t0\twaiting\twin\t/tmp\tctxval\t%3\tnotanumber\t24\t/tmp/transcript.jsonl\t1700000000";
        assert!(parse_line(line).is_none());
    }

    /// A `list-panes` line for pane `pane` of the working window `sess:0`.
    fn new_test_pane_line(pane: &str, agent_pane: &str, active: &str, command: &str) -> String {
        format!(
            "sess\t0\tworking\twin\t/tmp\t\t{pane}\t80\t24\t\t0\t\t\t{agent_pane}\t{active}\t{command}"
        )
    }

    fn new_test_windows(lines: &[String]) -> Vec<super::Window> {
        agent_panes(lines.iter().filter_map(|l| parse_line(l)).collect())
    }

    #[test]
    fn agent_panes_picks_the_published_agent_pane() {
        let lines = [
            new_test_pane_line("%1", "%2", "1", "nvim"),
            new_test_pane_line("%2", "%2", "0", "2.1.322"),
        ];

        let windows = new_test_windows(&lines);

        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].pane_id, "%2");
    }

    #[test]
    fn agent_panes_falls_back_to_the_active_pane_when_unpublished() {
        let lines = [
            new_test_pane_line("%1", "", "0", "zsh"),
            new_test_pane_line("%2", "", "1", "2.1.322"),
        ];

        let windows = new_test_windows(&lines);

        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].pane_id, "%2");
    }

    #[test]
    fn agent_panes_falls_back_to_the_active_pane_when_agent_pane_is_gone() {
        let lines = [
            new_test_pane_line("%1", "%9", "1", "2.1.322"),
            new_test_pane_line("%2", "%9", "0", "zsh"),
        ];

        let windows = new_test_windows(&lines);

        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].pane_id, "%1");
    }

    #[test]
    fn parse_line_agent_pane_back_to_a_shell_is_idle() {
        let line = new_test_pane_line("%2", "%2", "1", "zsh");

        let window = parse_line(&line).unwrap().window;

        assert_eq!(window.state, AgentState::Idle);
    }

    #[test]
    fn parse_line_shell_in_fallback_pane_keeps_state() {
        let line = new_test_pane_line("%2", "", "1", "zsh");

        let window = parse_line(&line).unwrap().window;

        assert_eq!(window.state, AgentState::Working);
    }

    #[test]
    fn branch_safe_is_branch_safe_and_unique_per_window() {
        assert_eq!(branch_safe("ee~fork: fix/x", "@42\n"), "ee-fork--fix-x-42");
    }
}
