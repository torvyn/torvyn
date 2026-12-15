//! Human-readable terminal output helpers.
//!
//! Provides styled output primitives used by command handlers to render
//! results in a visually clear, consistent format.

use crate::output::OutputContext;

/// Print a success checkmark with a message.
pub fn print_success(ctx: &OutputContext, message: &str) {
    if ctx.color_enabled {
        eprintln!("{} {message}", console::style("\u{2713}").green().bold());
    } else {
        eprintln!("[ok] {message}");
    }
}

/// Print a failure cross with a message.
pub fn print_failure(ctx: &OutputContext, message: &str) {
    if ctx.color_enabled {
        eprintln!("{} {message}", console::style("\u{2717}").red().bold());
    } else {
        eprintln!("[FAIL] {message}");
    }
}

/// Print a warning marker with a message.
///
/// Warnings are findings that do not fail a command. They still have to be
/// visible: a command that collects a warning and prints only its successes
/// tells the user everything is fine when it is not.
pub fn print_warning(ctx: &OutputContext, message: &str) {
    if ctx.color_enabled {
        eprintln!("{} {message}", console::style("\u{26a0}").yellow().bold());
    } else {
        eprintln!("[warn] {message}");
    }
}

/// Print a header line (e.g., "── Throughput ───────").
#[allow(dead_code)]
pub fn print_header(ctx: &OutputContext, title: &str) {
    let width = ctx.term_width as usize;
    let pad_len = width.saturating_sub(title.len() + 6);
    let line = "\u{2500}".repeat(pad_len.min(60));
    if ctx.color_enabled {
        eprintln!(
            "\n  {} {} {}",
            console::style("\u{2500}\u{2500}").dim(),
            console::style(title).bold(),
            console::style(line).dim()
        );
    } else {
        eprintln!("\n  -- {title} {}", "-".repeat(pad_len.min(60)));
    }
}

/// Print a key-value pair indented by 2 spaces.
pub fn print_kv(ctx: &OutputContext, key: &str, value: &str) {
    if ctx.color_enabled {
        eprintln!("  {}  {value}", console::style(format!("{key}:")).dim());
    } else {
        eprintln!("  {key}:  {value}");
    }
}

/// Print a directory tree.
///
/// # Parameters
/// - `entries`: List of (indent_level, name, is_last_sibling) tuples.
pub fn print_tree(ctx: &OutputContext, entries: &[(usize, &str, bool)]) {
    for (indent, name, is_last) in entries {
        let prefix: String = if *indent == 0 {
            String::new()
        } else {
            let mut p = String::new();
            for _ in 0..(*indent - 1) {
                p.push_str("\u{2502}   ");
            }
            if *is_last {
                p.push_str("\u{2514}\u{2500}\u{2500} ");
            } else {
                p.push_str("\u{251c}\u{2500}\u{2500} ");
            }
            p
        };
        if ctx.color_enabled {
            eprintln!("  {}{}", console::style(&prefix).dim(), name);
        } else {
            eprintln!("  {prefix}{name}");
        }
    }
}

/// Format a duration in seconds at a precision that keeps a short one
/// readable: `1.25s`, `8.6ms`, `113µs`.
///
/// A flow can finish in well under a millisecond, and printed as `0.00s` it
/// reads as no time at all beside the throughput computed from it.
///
/// The unit is chosen after rounding to the precision it is printed at, so a
/// value just under a unit boundary moves up to the next unit rather than
/// printing as `1000µs` or `1000.0ms`.
pub fn format_duration(secs: f64) -> String {
    let micros = (secs * 1_000_000.0).round();
    if micros < 1_000.0 {
        return format!("{micros:.0}µs");
    }
    let millis = (secs * 10_000.0).round() / 10.0;
    if millis < 1_000.0 {
        return format!("{millis:.1}ms");
    }
    format!("{secs:.2}s")
}

/// Format bytes into human-readable string (e.g., "4.2 MiB").
pub fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.1} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_duration_picks_a_unit_that_shows_the_value() {
        assert_eq!(format_duration(12.345), "12.35s");
        assert_eq!(format_duration(1.0), "1.00s");
        assert_eq!(format_duration(0.999), "999.0ms");
        assert_eq!(format_duration(0.008_64), "8.6ms");
        assert_eq!(format_duration(0.001), "1.0ms");
        assert_eq!(format_duration(0.000_113), "113µs");
        assert_eq!(format_duration(0.0), "0µs");
    }

    #[test]
    fn test_format_duration_rounds_before_choosing_a_unit() {
        // Just under a boundary, the value rounds up into the next unit.
        assert_eq!(format_duration(0.000_999_6), "1.0ms");
        assert_eq!(format_duration(0.999_96), "1.00s");
        // Just under, but rounding down, it stays where it is.
        assert_eq!(format_duration(0.000_999_4), "999µs");
        assert_eq!(format_duration(0.999_94), "999.9ms");
    }
}
