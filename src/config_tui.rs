use std::io::{self, IsTerminal, Write};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::style::Print;
use crossterm::terminal::{self, ClearType};
use crossterm::{cursor, execute, queue};

use crate::config::{Config, HomebrewTrack};
use crate::paths;
use crate::progress;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiAction {
    Continue,
    Save,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OptionKind {
    AutoCleanupInstall,
    AutoCleanupUpgrade,
    HomebrewTrack,
    DefaultNoQuarantine,
    DefaultVerbose,
}

struct OptionMeta {
    kind: OptionKind,
    label: &'static str,
    description: &'static str,
}

const OPTIONS: [OptionMeta; 5] = [
    OptionMeta {
        kind: OptionKind::AutoCleanupInstall,
        label: "Auto-cleanup after install",
        description: "Automatically clear cached downloads after 'rpm install'.",
    },
    OptionMeta {
        kind: OptionKind::AutoCleanupUpgrade,
        label: "Auto-cleanup after upgrade",
        description: "Automatically clear cached downloads after 'rpm upgrade'.",
    },
    OptionMeta {
        kind: OptionKind::HomebrewTrack,
        label: "Homebrew cask track",
        description: "Default download source for Homebrew casks (request, verified, or upstream).",
    },
    OptionMeta {
        kind: OptionKind::DefaultNoQuarantine,
        label: "Default --no-quarantine",
        description: "Strip Apple quarantine attributes by default on install, upgrade, and migrate.",
    },
    OptionMeta {
        kind: OptionKind::DefaultVerbose,
        label: "Default --verbose",
        description: "Enable verbose diagnostic output by default across commands.",
    },
];

pub struct ConfigTuiState {
    pub initial: Config,
    pub current: Config,
    pub selected: usize,
}

impl ConfigTuiState {
    pub fn new(config: Config) -> Self {
        Self {
            initial: config.clone(),
            current: config,
            selected: 0,
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.current != self.initial
    }

    pub fn move_up(&mut self) {
        if self.selected == 0 {
            self.selected = OPTIONS.len() - 1;
        } else {
            self.selected -= 1;
        }
    }

    pub fn move_down(&mut self) {
        self.selected = (self.selected + 1) % OPTIONS.len();
    }

    pub fn toggle_or_cycle_next(&mut self) {
        self.cycle_selected(true);
    }

    pub fn toggle_or_cycle_prev(&mut self) {
        self.cycle_selected(false);
    }

    fn cycle_selected(&mut self, forward: bool) {
        match OPTIONS[self.selected].kind {
            OptionKind::AutoCleanupInstall => {
                self.current.cleanup.auto_cleanup_install =
                    !self.current.cleanup.auto_cleanup_install;
            }
            OptionKind::AutoCleanupUpgrade => {
                self.current.cleanup.auto_cleanup_upgrade =
                    !self.current.cleanup.auto_cleanup_upgrade;
            }
            OptionKind::HomebrewTrack => {
                self.current.homebrew.track = if forward {
                    self.current.homebrew.track.next()
                } else {
                    self.current.homebrew.track.prev()
                };
            }
            OptionKind::DefaultNoQuarantine => {
                self.current.defaults.no_quarantine = !self.current.defaults.no_quarantine;
            }
            OptionKind::DefaultVerbose => {
                self.current.defaults.verbose = !self.current.defaults.verbose;
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> TuiAction {
        if key.kind != KeyEventKind::Press {
            return TuiAction::Continue;
        }

        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return TuiAction::Cancel;
        }

        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_up();
                TuiAction::Continue
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_down();
                TuiAction::Continue
            }
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Char(' ') => {
                self.toggle_or_cycle_next();
                TuiAction::Continue
            }
            KeyCode::Left | KeyCode::Char('h') => {
                self.toggle_or_cycle_prev();
                TuiAction::Continue
            }
            KeyCode::Enter | KeyCode::Char('s') | KeyCode::Char('S') => TuiAction::Save,
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q') => TuiAction::Cancel,
            _ => TuiAction::Continue,
        }
    }

    pub fn render_lines(&self, term_width: usize) -> Vec<String> {
        let max_width = term_width.max(20);
        let mut lines = Vec::with_capacity(10);

        let header = if self.is_dirty() {
            "\x1b[1;34m==>\x1b[0m \x1b[1mrpm configuration\x1b[0m \x1b[33m(unsaved changes)\x1b[0m"
                .to_string()
        } else {
            "\x1b[1;34m==>\x1b[0m \x1b[1mrpm configuration\x1b[0m".to_string()
        };
        lines.push(truncate_ansi_line(&header, max_width));
        lines.push(String::new());

        for (idx, opt) in OPTIONS.iter().enumerate() {
            let is_selected = idx == self.selected;
            let value_badge = self.format_value_badge(opt.kind);
            let row = if is_selected {
                format!(
                    "  \x1b[1;36m❯\x1b[0m \x1b[1m{:<28}\x1b[0m {}",
                    opt.label, value_badge
                )
            } else {
                format!("    {:<28} {}", opt.label, value_badge)
            };
            lines.push(truncate_ansi_line(&row, max_width));
        }

        lines.push(String::new());

        let desc = format!("  \x1b[90m{}\x1b[0m", OPTIONS[self.selected].description);
        lines.push(truncate_ansi_line(&desc, max_width));

        let footer =
            "  \x1b[90m↑/↓ move  •  Space/←/→ toggle  •  Enter/s save  •  q/Esc cancel\x1b[0m";
        lines.push(truncate_ansi_line(footer, max_width));

        lines
    }

    fn format_value_badge(&self, kind: OptionKind) -> String {
        match kind {
            OptionKind::AutoCleanupInstall => {
                format_bool_badge(self.current.cleanup.auto_cleanup_install)
            }
            OptionKind::AutoCleanupUpgrade => {
                format_bool_badge(self.current.cleanup.auto_cleanup_upgrade)
            }
            OptionKind::HomebrewTrack => format_track_badge(self.current.homebrew.track),
            OptionKind::DefaultNoQuarantine => {
                format_bool_badge(self.current.defaults.no_quarantine)
            }
            OptionKind::DefaultVerbose => format_bool_badge(self.current.defaults.verbose),
        }
    }
}

fn format_bool_badge(enabled: bool) -> String {
    if enabled {
        "[\x1b[1;32mON\x1b[0m]".to_string()
    } else {
        "[\x1b[90mOFF\x1b[0m]".to_string()
    }
}

fn format_track_badge(track: HomebrewTrack) -> String {
    match track {
        HomebrewTrack::Request => "[\x1b[1;36mrequest\x1b[0m]".to_string(),
        HomebrewTrack::Default => "[\x1b[1;32mverified\x1b[0m]".to_string(),
        HomebrewTrack::Upstream => "[\x1b[1;33mupstream\x1b[0m]".to_string(),
    }
}

/// Truncates a string containing ANSI SGR sequences so its visible column count
/// never exceeds `max_cols`, appending `\x1b[0m` if truncated mid-style.
fn truncate_ansi_line(s: &str, max_cols: usize) -> String {
    if progress::visible_width(s) <= max_cols {
        return s.to_string();
    }

    let target = max_cols.saturating_sub(1);
    let mut out = String::new();
    let mut visible = 0usize;
    let mut chars = s.chars().peekable();
    let mut saw_escape = false;

    while let Some(c) = chars.next() {
        if c == '\x1b' {
            saw_escape = true;
            out.push(c);
            while let Some(esc_c) = chars.next() {
                out.push(esc_c);
                if esc_c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            if visible >= target {
                break;
            }
            out.push(c);
            visible += 1;
        }
    }

    if max_cols > 0 {
        out.push('…');
    }
    if saw_escape {
        out.push_str("\x1b[0m");
    }
    out
}

pub fn print_config_summary(cfg: &Config, verbose: bool) {
    println!("\x1b[1;34m==>\x1b[0m \x1b[1mrpm configuration\x1b[0m");
    println!(
        "  • {:<28} {}",
        OPTIONS[0].label,
        format_bool_badge(cfg.cleanup.auto_cleanup_install)
    );
    println!(
        "  • {:<28} {}",
        OPTIONS[1].label,
        format_bool_badge(cfg.cleanup.auto_cleanup_upgrade)
    );
    println!(
        "  • {:<28} [\x1b[1;36m{}\x1b[0m]",
        OPTIONS[2].label,
        cfg.homebrew.track.display_label()
    );
    println!(
        "  • {:<28} {}",
        OPTIONS[3].label,
        format_bool_badge(cfg.defaults.no_quarantine)
    );
    println!(
        "  • {:<28} {}",
        OPTIONS[4].label,
        format_bool_badge(cfg.defaults.verbose)
    );
    if verbose {
        println!(
            "  \x1b[90mConfig file: {}\x1b[0m",
            paths::config_file_path().display()
        );
    }
}

struct RawModeGuard;

impl RawModeGuard {
    fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(e) = execute!(stdout, cursor::Hide) {
            let _ = terminal::disable_raw_mode();
            return Err(e);
        }
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = execute!(stdout, cursor::Show);
        let _ = terminal::disable_raw_mode();
    }
}

fn draw_inline(
    stdout: &mut io::Stdout,
    lines: &[String],
    prev_line_count: usize,
) -> io::Result<()> {
    if prev_line_count > 0 {
        execute!(stdout, cursor::MoveUp(prev_line_count as u16))?;
    }
    for line in lines {
        queue!(
            stdout,
            Print("\r"),
            terminal::Clear(ClearType::UntilNewLine),
            Print(line),
            Print("\r\n")
        )?;
    }
    stdout.flush()
}

pub fn run_config_tui(verbose: bool) -> i32 {
    let cfg = Config::load_or_default();

    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        print_config_summary(&cfg, verbose);
        return 0;
    }

    let guard = match RawModeGuard::enter() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("\x1b[31mFailed to initialize terminal UI:\x1b[0m {}", e);
            return 1;
        }
    };

    let mut state = ConfigTuiState::new(cfg);
    let mut stdout = io::stdout();
    let mut prev_line_count = 0usize;

    let action = loop {
        let width = terminal::size()
            .map(|(w, _)| w as usize)
            .unwrap_or_else(|_| progress::get_terminal_width());
        let lines = state.render_lines(width);
        if let Err(e) = draw_inline(&mut stdout, &lines, prev_line_count) {
            drop(guard);
            eprintln!("\x1b[31mFailed to render terminal UI:\x1b[0m {}", e);
            return 1;
        }
        prev_line_count = lines.len();

        match event::read() {
            Ok(Event::Key(key)) => match state.handle_key(key) {
                TuiAction::Continue => {}
                action => break action,
            },
            Ok(Event::Resize(_, _)) => continue,
            Ok(_) => {}
            Err(e) => {
                drop(guard);
                eprintln!("\x1b[31mFailed to read terminal input:\x1b[0m {}", e);
                return 1;
            }
        }
    };

    drop(guard);

    match action {
        TuiAction::Save => {
            if state.is_dirty() {
                if let Err(e) = state.current.save() {
                    eprintln!("\x1b[31mFailed to save configuration:\x1b[0m {}", e);
                    return 1;
                }
                println!("\x1b[1;34m==>\x1b[0m Configuration saved.");
                if verbose {
                    println!(
                        "  \x1b[90mSaved to: {}\x1b[0m",
                        paths::config_file_path().display()
                    );
                }
            } else {
                println!("\x1b[1;34m==>\x1b[0m Configuration unchanged.");
            }
            0
        }
        TuiAction::Cancel => {
            println!("\x1b[90m==>\x1b[0m Configuration cancelled (no changes saved).");
            0
        }
        TuiAction::Continue => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEventState;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    #[test]
    fn test_navigation_wraps_around() {
        let mut state = ConfigTuiState::new(Config::default());
        assert_eq!(state.selected, 0);

        state.move_up();
        assert_eq!(state.selected, 4);

        state.move_down();
        assert_eq!(state.selected, 0);

        for _ in 0..4 {
            state.move_down();
        }
        assert_eq!(state.selected, 4);
    }

    #[test]
    fn test_toggle_all_five_options_and_dirty_flag() {
        let mut state = ConfigTuiState::new(Config::default());
        assert!(!state.is_dirty());

        // 0: Auto-cleanup after install
        assert_eq!(
            state.handle_key(key(KeyCode::Char(' '))),
            TuiAction::Continue
        );
        assert!(state.current.cleanup.auto_cleanup_install);
        assert!(state.is_dirty());

        // 1: Auto-cleanup after upgrade
        state.handle_key(key(KeyCode::Down));
        state.handle_key(key(KeyCode::Right));
        assert!(state.current.cleanup.auto_cleanup_upgrade);

        // 2: Homebrew track (Request -> Default -> Upstream -> Request, and Left reverses)
        state.handle_key(key(KeyCode::Down));
        assert_eq!(state.current.homebrew.track, HomebrewTrack::Request);
        state.handle_key(key(KeyCode::Right));
        assert_eq!(state.current.homebrew.track, HomebrewTrack::Default);
        state.handle_key(key(KeyCode::Right));
        assert_eq!(state.current.homebrew.track, HomebrewTrack::Upstream);
        state.handle_key(key(KeyCode::Left));
        assert_eq!(state.current.homebrew.track, HomebrewTrack::Default);

        // 3: Default --no-quarantine
        state.handle_key(key(KeyCode::Down));
        state.handle_key(key(KeyCode::Char(' ')));
        assert!(state.current.defaults.no_quarantine);

        // 4: Default --verbose
        state.handle_key(key(KeyCode::Down));
        state.handle_key(key(KeyCode::Char(' ')));
        assert!(state.current.defaults.verbose);
    }

    #[test]
    fn test_save_cancel_ctrl_c_and_ignore_release() {
        let mut state = ConfigTuiState::new(Config::default());

        let release = KeyEvent {
            code: KeyCode::Enter,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Release,
            state: KeyEventState::NONE,
        };
        assert_eq!(state.handle_key(release), TuiAction::Continue);

        assert_eq!(state.handle_key(key(KeyCode::Enter)), TuiAction::Save);
        assert_eq!(state.handle_key(key(KeyCode::Char('s'))), TuiAction::Save);
        assert_eq!(state.handle_key(key(KeyCode::Char('S'))), TuiAction::Save);

        assert_eq!(state.handle_key(key(KeyCode::Esc)), TuiAction::Cancel);
        assert_eq!(state.handle_key(key(KeyCode::Char('q'))), TuiAction::Cancel);
        assert_eq!(state.handle_key(key(KeyCode::Char('Q'))), TuiAction::Cancel);

        let ctrl_c = KeyEvent {
            code: KeyCode::Char('c'),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        };
        assert_eq!(state.handle_key(ctrl_c), TuiAction::Cancel);
    }

    #[test]
    fn test_render_lines_fixed_height_and_width_cap() {
        let mut state = ConfigTuiState::new(Config::default());
        let lines_clean = state.render_lines(100);
        assert_eq!(lines_clean.len(), 10);
        assert!(lines_clean.iter().any(|l| l.contains("Auto-cleanup after install")));
        assert!(lines_clean.iter().any(|l| l.contains("Auto-cleanup after upgrade")));
        assert!(lines_clean.iter().any(|l| l.contains("Homebrew cask track")));
        assert!(lines_clean.iter().any(|l| l.contains("Default --no-quarantine")));
        assert!(lines_clean.iter().any(|l| l.contains("Default --verbose")));
        assert!(!lines_clean[0].contains("unsaved changes"));

        state.toggle_or_cycle_next();
        let lines_dirty = state.render_lines(40);
        assert_eq!(lines_dirty.len(), 10);
        assert!(lines_dirty[0].contains("unsaved changes"));
        for line in &lines_dirty {
            assert!(
                progress::visible_width(line) <= 40,
                "Line exceeded terminal width 40: {:?}",
                line
            );
        }
    }
}
