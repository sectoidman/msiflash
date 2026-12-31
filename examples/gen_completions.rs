//! Generates bash, zsh, and fish completion scripts from `msiflash::cli::Cli`.
//! Kept as a dev-only example so `clap_complete` is never linked into the release binary.

use clap::{Command, CommandFactory, ValueHint};
use clap_complete::{generate, Shell};
use msiflash::cli::Cli;
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::PathBuf;

/// Collect every (path, command) node recursively for our clean bash generator.
fn walk_cmds<'a>(prefix: &str, cmd: &'a Command, out: &mut Vec<(String, &'a Command)>) {
    out.push((prefix.to_string(), cmd));
    for sub in cmd.get_subcommands() {
        if sub.is_hide_set() {
            continue;
        }
        let child = format!("{prefix}:{}", sub.get_name());
        walk_cmds(&child, sub, out);
    }
}

/// Emit an idiomatic bash completion script directly from `clap::Command`:
/// - Never offers `-`/`--` flags unless the current word starts with `-`.
/// - Hands back to bash's native file completion (`-o default`) whenever a
///   positional file path or file-taking option value is expected.
/// - Disables default file fallback when completing subcommands, non-file
///   options (e.g. `--serial`), or leaf commands that take no positional args.
fn generate_bash(root: &Command, w: &mut dyn Write) -> io::Result<()> {
    let mut nodes = Vec::new();
    walk_cmds("msiflash", root, &mut nodes);

    // Every option across the tree that consumes the following word as a value,
    // so the subcommand scanner skips option values when tracking `cmd`.
    let mut value_opts = BTreeSet::new();
    for (_, c) in &nodes {
        for a in c.get_arguments() {
            if !a.is_positional() && a.get_action().takes_values() {
                if let Some(l) = a.get_long() {
                    value_opts.insert(format!("--{l}"));
                }
                if let Some(s) = a.get_short() {
                    value_opts.insert(format!("-{s}"));
                }
            }
        }
    }
    let val_opt_pat: String = value_opts.into_iter().collect::<Vec<_>>().join("|");

    writeln!(w, "_msiflash() {{")?;
    writeln!(w, "    local cur prev cmd i skip=0")?;
    writeln!(w, "    COMPREPLY=()")?;
    writeln!(w, "    cur=\"${{COMP_WORDS[COMP_CWORD]}}\"")?;
    writeln!(w, "    prev=\"${{COMP_WORDS[COMP_CWORD-1]}}\"")?;
    writeln!(w, "    cmd=\"msiflash\"")?;
    writeln!(w)?;
    writeln!(w, "    for ((i=1; i<COMP_CWORD; i++)); do")?;
    writeln!(w, "        local word=\"${{COMP_WORDS[i]}}\"")?;
    writeln!(w, "        if (( skip )); then skip=0; continue; fi")?;
    writeln!(w, "        case \"$word\" in")?;
    if !val_opt_pat.is_empty() {
        writeln!(w, "            {val_opt_pat}) skip=1; continue ;;")?;
    }
    writeln!(w, "            -*) continue ;;")?;
    writeln!(w, "        esac")?;
    writeln!(w, "        case \"$cmd:$word\" in")?;
    for (path, c) in &nodes {
        for sub in c.get_subcommands() {
            if sub.is_hide_set() {
                continue;
            }
            let next = format!("{path}:{}", sub.get_name());
            writeln!(w, "            {next}) cmd=\"{next}\" ;;")?;
        }
    }
    writeln!(w, "        esac")?;
    writeln!(w, "    done")?;
    writeln!(w)?;
    writeln!(w, "    case \"$cmd\" in")?;

    for (path, c) in &nodes {
        let mut flags = Vec::new();
        let mut prev_arms = Vec::new();
        for a in c.get_arguments() {
            if a.is_positional() || a.is_hide_set() {
                continue;
            }
            let mut names = Vec::new();
            if let Some(s) = a.get_short() {
                names.push(format!("-{s}"));
            }
            if let Some(l) = a.get_long() {
                names.push(format!("--{l}"));
            }
            flags.extend(names.iter().cloned());
            if a.get_action().takes_values() && !names.is_empty() {
                let pat = names.join("|");
                let pvs: Vec<String> = a
                    .get_possible_values()
                    .into_iter()
                    .filter(|v| !v.is_hide_set())
                    .map(|v| v.get_name().to_string())
                    .collect();
                let is_file = matches!(
                    a.get_value_hint(),
                    ValueHint::AnyPath | ValueHint::FilePath | ValueHint::DirPath
                );
                if !pvs.is_empty() {
                    prev_arms.push(format!(
                        "                {pat}) COMPREPLY=( $(compgen -W \"{}\" -- \"$cur\") ); compopt +o default 2>/dev/null; return 0 ;;",
                        pvs.join(" ")
                    ));
                } else if is_file {
                    // Leave COMPREPLY empty with `-o default` active -> native shell file completion.
                    prev_arms.push(format!("                {pat}) return 0 ;;"));
                } else {
                    prev_arms.push(format!(
                        "                {pat}) compopt +o default 2>/dev/null; return 0 ;;"
                    ));
                }
            }
        }
        let subcmds: Vec<&str> = c
            .get_subcommands()
            .filter(|s| !s.is_hide_set())
            .map(Command::get_name)
            .collect();
        let takes_file_pos = c.get_positionals().any(|a| {
            matches!(
                a.get_value_hint(),
                ValueHint::AnyPath | ValueHint::FilePath | ValueHint::DirPath
            )
        });

        writeln!(w, "        {path})")?;
        if !prev_arms.is_empty() {
            writeln!(w, "            case \"$prev\" in")?;
            for arm in prev_arms {
                writeln!(w, "{arm}")?;
            }
            writeln!(w, "            esac")?;
        }
        if !flags.is_empty() {
            writeln!(w, "            if [[ \"$cur\" == -* ]]; then")?;
            writeln!(
                w,
                "                COMPREPLY=( $(compgen -W \"{}\" -- \"$cur\") )",
                flags.join(" ")
            )?;
            writeln!(w, "                compopt +o default 2>/dev/null")?;
            writeln!(w, "                return 0")?;
            writeln!(w, "            fi")?;
        }
        if !subcmds.is_empty() {
            writeln!(
                w,
                "            COMPREPLY=( $(compgen -W \"{}\" -- \"$cur\") )",
                subcmds.join(" ")
            )?;
            writeln!(w, "            compopt +o default 2>/dev/null")?;
        } else if !takes_file_pos {
            writeln!(w, "            compopt +o default 2>/dev/null")?;
        }
        // When `takes_file_pos` is true and `cur != -*`, leave COMPREPLY=() so
        // bash's `-o default` handles native file/directory completion.
        writeln!(w, "            ;;")?;
    }

    writeln!(w, "    esac")?;
    writeln!(w, "}}")?;
    writeln!(w)?;
    writeln!(w, "complete -F _msiflash -o default msiflash")?;
    Ok(())
}

fn main() -> io::Result<()> {
    let out_dir = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/completions"));
    fs::create_dir_all(&out_dir)?;

    let mut cmd = Cli::command();
    cmd.build();
    generate_bash(&cmd, &mut File::create(out_dir.join("msiflash.bash"))?)?;

    for (shell, file_name) in [(Shell::Zsh, "_msiflash"), (Shell::Fish, "msiflash.fish")] {
        let mut f = File::create(out_dir.join(file_name))?;
        generate(shell, &mut cmd, "msiflash", &mut f);
    }
    Ok(())
}
