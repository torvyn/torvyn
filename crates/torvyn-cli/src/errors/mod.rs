//! CLI error types and exit code mapping.
//!
//! The [`CliError`] type wraps all possible error conditions from every
//! subcommand and maps them to user-facing error output and exit codes.

pub mod diagnostic;

use crate::output::OutputContext;

/// Top-level CLI error type.
///
/// ## Invariants
/// - Every variant maps to a specific exit code.
/// - Every variant carries enough context for a four-part error message.
///
/// ## Error codes (per Doc 10 C07-2, Doc 09 G-08)
/// - E0001–E0099: General CLI errors
/// - E0100–E0199: Contract errors
/// - E0200–E0299: Linking errors
/// - E0300–E0399: Resource errors
/// - E0400–E0499: Reactor errors
/// - E0500–E0599: Security errors
/// - E0600–E0699: Packaging errors
/// - E0700–E0799: Configuration errors
#[derive(Debug)]
pub enum CliError {
    /// Configuration file not found or invalid.
    Config {
        /// What went wrong.
        detail: String,
        /// File path (if applicable).
        file: Option<String>,
        /// How to fix it.
        suggestion: String,
    },
    /// WIT contract validation failure.
    Contract {
        /// What went wrong.
        detail: String,
        /// Detailed diagnostic messages.
        diagnostics: Vec<String>,
    },
    /// Pipeline linking/composition failure.
    Link {
        /// What went wrong.
        detail: String,
        /// Detailed diagnostic messages.
        diagnostics: Vec<String>,
    },
    /// Runtime execution failure.
    Runtime {
        /// What went wrong.
        detail: String,
        /// Additional context.
        context: Option<String>,
    },
    /// Packaging or publish failure.
    Packaging {
        /// What went wrong.
        detail: String,
        /// How to fix it.
        suggestion: String,
    },
    /// Security/capability failure.
    Security {
        /// What went wrong.
        detail: String,
        /// How to fix it.
        suggestion: String,
    },
    /// Environment issue (missing tool, wrong version).
    #[allow(dead_code)]
    Environment {
        /// What went wrong.
        detail: String,
        /// How to fix it.
        fix: String,
    },
    /// Filesystem error (can't create directory, can't write file).
    Io {
        /// What went wrong.
        detail: String,
        /// File path (if applicable).
        path: Option<String>,
    },
    /// Generic internal error (should not normally reach users).
    #[allow(dead_code)]
    Internal {
        /// What went wrong.
        detail: String,
    },
    /// Command not yet implemented.
    #[allow(dead_code)]
    NotImplemented {
        /// Command name.
        command: String,
    },
    /// The command already reported this failure in its own output, and this
    /// error exists only to set the exit code.
    ///
    /// A command that produces a report *and* fails — a pipeline run that
    /// aborted partway through — renders the report first. In human output the
    /// failure is then printed as a normal error, but in JSON the report
    /// already carries `success: false` and a `failure` object, and printing a
    /// second document would leave a consumer with two JSON values on stdout.
    AlreadyReported,
    /// A signal stopped the command.
    Interrupted {
        /// The signal.
        signal: torvyn_host::ShutdownSignal,
        /// What was left undone, when something was. `None` when the command
        /// stopped in good order and has reported what it did, and this error
        /// exists only to set the exit code.
        unfinished: Option<String>,
    },
}

impl CliError {
    /// Map this error to a process exit code.
    ///
    /// - Returns 1 for command failures (validation, runtime, packaging).
    /// - Returns 2 for usage errors (bad config, missing files).
    /// - Returns 3 for environment errors (missing tools).
    /// - Returns 128 plus the signal's number for a command a signal stopped:
    ///   130 for Ctrl+C. It is what a shell reports for a process the signal
    ///   ended.
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Config { .. } => 2,
            Self::Contract { .. } => 1,
            Self::Link { .. } => 1,
            Self::Runtime { .. } => 1,
            Self::Packaging { .. } => 1,
            Self::Security { .. } => 1,
            Self::Environment { .. } => 3,
            Self::Io { .. } => 2,
            Self::Internal { .. } => 1,
            Self::NotImplemented { .. } => 1,
            Self::AlreadyReported => 1,
            Self::Interrupted { signal, .. } => 128 + signal.number(),
        }
    }

    /// Render this error to the terminal.
    ///
    /// COLD PATH — called at most once per invocation.
    pub fn render(&self, ctx: &OutputContext) {
        use crate::cli::OutputFormat;
        if matches!(
            self,
            Self::AlreadyReported
                | Self::Interrupted {
                    unfinished: None,
                    ..
                }
        ) {
            return;
        }
        match ctx.format {
            OutputFormat::Json => {
                let err_obj = self.to_json_value();
                crate::output::json::print_json(&err_obj);
            }
            OutputFormat::Human => {
                diagnostic::render_cli_error(ctx, self);
            }
        }
    }

    /// Convert to a JSON-serializable value.
    fn to_json_value(&self) -> serde_json::Value {
        match self {
            Self::Config {
                detail,
                file,
                suggestion,
            } => serde_json::json!({
                "error": true,
                "category": "config",
                "detail": detail,
                "file": file,
                "suggestion": suggestion,
            }),
            Self::Contract {
                detail,
                diagnostics,
            } => serde_json::json!({
                "error": true,
                "category": "contract",
                "detail": detail,
                "diagnostics": diagnostics,
            }),
            Self::Link {
                detail,
                diagnostics,
            } => serde_json::json!({
                "error": true,
                "category": "link",
                "detail": detail,
                "diagnostics": diagnostics,
            }),
            Self::Runtime { detail, context } => serde_json::json!({
                "error": true,
                "category": "runtime",
                "detail": detail,
                "context": context,
            }),
            Self::Packaging { detail, suggestion } => serde_json::json!({
                "error": true,
                "category": "packaging",
                "detail": detail,
                "suggestion": suggestion,
            }),
            Self::Security { detail, suggestion } => serde_json::json!({
                "error": true,
                "category": "security",
                "detail": detail,
                "suggestion": suggestion,
            }),
            Self::Environment { detail, fix } => serde_json::json!({
                "error": true,
                "category": "environment",
                "detail": detail,
                "fix": fix,
            }),
            Self::Io { detail, path } => serde_json::json!({
                "error": true,
                "category": "io",
                "detail": detail,
                "path": path,
            }),
            Self::Internal { detail } => serde_json::json!({
                "error": true,
                "category": "internal",
                "detail": detail,
            }),
            Self::NotImplemented { command } => serde_json::json!({
                "error": true,
                "category": "not_implemented",
                "detail": format!("Command '{command}' is not yet implemented (Part B)"),
            }),
            // Never rendered — `render` returns before reaching this.
            Self::AlreadyReported => serde_json::json!({
                "error": true,
                "category": "already_reported",
            }),
            Self::Interrupted { signal, unfinished } => serde_json::json!({
                "error": true,
                "category": "interrupted",
                "signal": signal.to_string(),
                "detail": unfinished,
            }),
        }
    }
}

impl From<torvyn_types::TorvynError> for CliError {
    fn from(err: torvyn_types::TorvynError) -> Self {
        match err {
            torvyn_types::TorvynError::Config(e) => CliError::Config {
                detail: e.to_string(),
                file: None,
                suggestion: "Check your Torvyn.toml for errors.".into(),
            },
            torvyn_types::TorvynError::Contract(e) => CliError::Contract {
                detail: e.to_string(),
                diagnostics: vec![],
            },
            torvyn_types::TorvynError::Link(e) => CliError::Link {
                detail: e.to_string(),
                diagnostics: vec![],
            },
            torvyn_types::TorvynError::Resource(e) => CliError::Runtime {
                detail: e.to_string(),
                context: Some("resource error".into()),
            },
            torvyn_types::TorvynError::Reactor(e) => CliError::Runtime {
                detail: e.to_string(),
                context: Some("reactor error".into()),
            },
            torvyn_types::TorvynError::Security(e) => CliError::Security {
                detail: e.to_string(),
                suggestion: "Check capability grants in your security configuration.".into(),
            },
            torvyn_types::TorvynError::Packaging(e) => CliError::Packaging {
                detail: e.to_string(),
                suggestion: "Check your packaging configuration.".into(),
            },
            torvyn_types::TorvynError::Process(e) => CliError::Runtime {
                detail: e.to_string(),
                context: Some("component process error".into()),
            },
            torvyn_types::TorvynError::Engine(e) => CliError::Runtime {
                detail: e.to_string(),
                context: Some("engine error".into()),
            },
            torvyn_types::TorvynError::Io(e) => CliError::Io {
                detail: e.to_string(),
                path: None,
            },
        }
    }
}

impl From<std::io::Error> for CliError {
    fn from(err: std::io::Error) -> Self {
        CliError::Io {
            detail: err.to_string(),
            path: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use torvyn_host::ShutdownSignal;

    /// The code a shell gives a process the signal ended, which is the one
    /// the CLI reference documents for Ctrl+C.
    #[test]
    fn a_command_stopped_by_a_signal_exits_as_a_shell_would_report_it() {
        for (signal, code) in [
            (ShutdownSignal::Interrupt, 130),
            (ShutdownSignal::Terminate, 143),
        ] {
            for unfinished in [None, Some("the flow had not drained".to_owned())] {
                let error = CliError::Interrupted { signal, unfinished };
                assert_eq!(error.exit_code(), code, "{error:?}");
            }
        }
    }

    #[test]
    fn an_interruption_in_json_names_the_signal_and_what_was_left_undone() {
        let error = CliError::Interrupted {
            signal: ShutdownSignal::Terminate,
            unfinished: Some("the flow had not drained".into()),
        };
        let json = error.to_json_value();
        assert_eq!(json["error"], true);
        assert_eq!(json["category"], "interrupted");
        assert_eq!(json["signal"], "SIGTERM");
        assert_eq!(json["detail"], "the flow had not drained");
    }
}
