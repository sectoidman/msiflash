//! Rich inline terminal UI: rounded Unicode cards, styled status badges,
//! smooth indicatif progress bars/spinners, and clean fallback for pipes /
//! NO_COLOR (console & indicatif both auto-disable ANSI/bars off-TTY).

use crate::util::{err, Result};
use console::{measure_text_width, style};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use std::io::{self, IsTerminal, Write};
use std::time::Duration;

fn render_card(
    mut out: impl Write,
    title: &str,
    rows: &[(&str, String)],
    accent_warn: bool,
) -> io::Result<()> {
    let label_w = rows
        .iter()
        .map(|(k, _)| measure_text_width(k))
        .max()
        .unwrap_or(0)
        .max(10);
    let title_text = format!(" {title} ");
    let content_w = rows
        .iter()
        .map(|(_, v)| 2 + label_w + 3 + measure_text_width(v) + 2)
        .max()
        .unwrap_or(40)
        .max(measure_text_width(&title_text) + 4)
        .max(58);

    let paint = |s: &str| {
        if accent_warn {
            style(s).yellow().to_string()
        } else {
            style(s).cyan().to_string()
        }
    };

    let fill = content_w.saturating_sub(measure_text_width(&title_text) + 1);
    let styled_title = if accent_warn {
        style(&title_text).yellow().bold().to_string()
    } else {
        style(&title_text).cyan().bold().to_string()
    };

    writeln!(out)?;
    writeln!(
        out,
        "{}{}{}{}",
        paint("╭─"),
        styled_title,
        paint(&"─".repeat(fill)),
        paint("╮")
    )?;
    for (k, v) in rows {
        let k_pad = label_w.saturating_sub(measure_text_width(k));
        let line_w = 2 + label_w + 3 + measure_text_width(v);
        let r_pad = content_w.saturating_sub(line_w);
        writeln!(
            out,
            "{}  {}{}   {}{}{}",
            paint("│"),
            style(k).dim(),
            " ".repeat(k_pad),
            v,
            " ".repeat(r_pad),
            paint("│")
        )?;
    }
    writeln!(
        out,
        "{}{}{}",
        paint("╰"),
        paint(&"─".repeat(content_w)),
        paint("╯")
    )?;
    Ok(())
}

/// Print a rounded key-value summary card to stdout.
pub fn card(title: &str, rows: &[(&str, String)]) {
    let _ = render_card(io::stdout().lock(), title, rows, false);
}

/// Print a warning/gated-operation card to stderr.
pub fn warn_card(title: &str, rows: &[(&str, String)]) {
    let _ = render_card(io::stderr().lock(), title, rows, true);
}

pub fn step(msg: &str) {
    eprintln!("  {} {msg}", style("▸").cyan().bold());
}

pub fn note(msg: &str) {
    eprintln!("  {} {}", style("i").blue().bold(), style(msg).dim());
}

pub fn warn(msg: &str) {
    eprintln!("  {} {}", style("!").yellow().bold(), style(msg).yellow());
}

pub fn error(msg: &str) {
    eprintln!("  {} {}", style("✗ error:").red().bold(), msg);
}

pub fn badge_ok(label: &str) -> String {
    style(format!("✓ {label}")).green().bold().to_string()
}

pub fn badge_err(label: &str) -> String {
    style(format!("✗ {label}")).red().bold().to_string()
}

pub fn badge_warn(label: &str) -> String {
    style(format!("! {label}")).yellow().bold().to_string()
}

pub fn accent(s: impl std::fmt::Display) -> String {
    style(s).cyan().bold().to_string()
}

pub fn bold(s: impl std::fmt::Display) -> String {
    style(s).bold().to_string()
}

pub fn dim(s: impl std::fmt::Display) -> String {
    style(s).dim().to_string()
}

pub fn hex_spaced(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Format an integer with comma thousands separators (`3,670,016`).
pub fn commas(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn bar_target() -> ProgressDrawTarget {
    if cfg!(test) {
        ProgressDrawTarget::hidden()
    } else {
        ProgressDrawTarget::stderr_with_hz(12)
    }
}

/// Byte progress bar with throughput and ETA (auto-hidden when stderr is not a TTY).
pub fn bytes_bar(total: u64, label: &str) -> ProgressBar {
    let pb = ProgressBar::with_draw_target(Some(total), bar_target());
    pb.set_style(
        ProgressStyle::with_template(
            "  {prefix:.cyan.bold} [{elapsed_precise}] {bar:28.cyan/blue} {bytes}/{total_bytes} ({bytes_per_sec}, ETA {eta})",
        )
        .unwrap()
        .progress_chars("━╸─"),
    );
    pb.set_prefix(label.to_string());
    pb
}

/// Discrete step progress bar (e.g. 56 scaler banks) with live phase message.
pub fn steps_bar(total: u64, label: &str) -> ProgressBar {
    let pb = ProgressBar::with_draw_target(Some(total), bar_target());
    pb.set_style(
        ProgressStyle::with_template(
            "  {prefix:.cyan.bold} [{elapsed_precise}] {bar:24.cyan/blue} {pos}/{len}  {msg:.dim}  (ETA {eta})",
        )
        .unwrap()
        .progress_chars("━╸─"),
    );
    pb.set_prefix(label.to_string());
    pb
}

/// Auto-clearing braille spinner guard: clears cleanly on `.finish()` or on
/// scope exit (including early `?` error returns).
pub struct Spinner(ProgressBar);

impl Spinner {
    pub fn finish(self) {
        // Drop clears the spinner.
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.0.finish_and_clear();
    }
}

/// Braille spinner for short blocking hardware operations.
pub fn spinner(msg: &str) -> Spinner {
    let pb = ProgressBar::with_draw_target(None, bar_target());
    pb.set_style(
        ProgressStyle::with_template("  {spinner:.cyan} {msg}")
            .unwrap()
            .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏", "✓"]),
    );
    pb.set_message(msg.to_string());
    pb.enable_steady_tick(Duration::from_millis(80));
    Spinner(pb)
}

/// Render a warning confirmation card to stderr and require either `--yes`
/// or interactive confirmation typing `token` (e.g. `FLASH` or `BOOT`) on a TTY.
pub fn confirm_card(yes: bool, token: &str, title: &str, rows: &[(&str, String)]) -> Result<()> {
    warn_card(title, rows);
    if yes {
        note("confirmed explicitly via --yes");
        return Ok(());
    }
    if !io::stdin().is_terminal() {
        return Err(err(
            "refusing gated operation: no terminal for confirmation (use --yes to confirm explicitly)",
        )
        .into());
    }
    eprint!("  Type {} to confirm: ", style(token).yellow().bold());
    io::stderr().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    if line.trim() != token {
        return Err(err("confirmation declined").into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_borders_align_with_ansi_styles() {
        let mut buf = Vec::new();
        let rows = [
            ("Scaler ID", format!("{} {}", accent("d4/12"), dim("(RTD2739)"))),
            ("Status", badge_ok("verified")),
        ];
        render_card(&mut buf, "Test Card", &rows, false).unwrap();
        let text = String::from_utf8(buf).unwrap();
        let widths: Vec<usize> = text
            .lines()
            .filter(|l| !l.is_empty())
            .map(measure_text_width)
            .collect();
        assert!(widths.len() == 4);
        assert!(widths.iter().all(|&w| w == widths[0]), "misaligned box widths: {widths:?}");
    }

    #[test]
    fn commas_formats_sizes() {
        assert_eq!(commas(0), "0");
        assert_eq!(commas(512), "512");
        assert_eq!(commas(63928), "63,928");
        assert_eq!(commas(3670016), "3,670,016");
    }
}