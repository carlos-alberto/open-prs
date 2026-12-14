//! List open PRs on GitHub, Forgejo and Gitea with their review and CI status, in a TUI.
//!
//! The sources come from --github, --forgejo and --gt, else from the config file, else it searches
//! github.com for the PRs that involve you. s in the TUI adds, edits and deletes them.
//!
//! The flags set how the TUI starts, and m, a, n, w, u, f, d and g toggle them while it runs.
//! It reloads every SECONDS (default 60) and keeps the cursor on the same PR. Keys:
//! enter/o open the PR in the browser, y copy its URL, r reload now, q quit.
//!
//! When stdout isn't a terminal it prints one tab-separated line per PR instead:
//! host, repo, number, status, author, title, url, ci, notes, comments.

mod app;
mod config;
mod desktop;
mod http;
mod manage;
mod notify;
mod palette;
mod pr;
mod preview;
mod reviewers;
mod seen;
mod sources;
mod token;

use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use clap::Parser;

use crate::config::Source;
use crate::pr::{Ci, Filter, Group, Note, Status, pick};
use crate::seen::Seen;

#[derive(Parser)]
#[command(
    name = "open_prs",
    about = "List open PRs on GitHub, Forgejo and Gitea with their review and CI status.",
    after_help = "Sources: --github, --forgejo and --gt replace the ones in the config file \
                  ($XDG_CONFIG_HOME/open_prs/config.toml, else ~/.config/open_prs/config.toml). \
                  Without source flags or a config file, it searches github.com for involves:@me. A source with \
                  auth = \"token\" uses a token of its own, from its token_command, the \
                  keychain or its token_env. auth = \"gt\" uses gt api; gh and tea logins are \
                  deprecated: a later version will remove them.\n\
                  Keys: enter/o open the PR in the browser, p preview it, v ask for reviews \
                  (with --writes or writes = true in the config file), \
                  y copy its URL, \
                  r reload now, R retry failed sources, t switch table view, : actions, X reset filters, \
                  m/a/n/w/u/f/d/g toggle the flags, / changes the words, space marks the PR \
                  as seen, b turns notifications on or off, s add, edit and delete sources, ? every key, q quit.\n\
                  A PR is new when it changed since you last opened or previewed it; \
                  $XDG_STATE_HOME/open_prs/seen.json, else ~/.local/state/open_prs/seen.json, \
                  keeps when that was.\n\
                  When stdout isn't a terminal, it prints one tab-separated line per PR: \
                  host, repo, number, status, author, title, url, ci (passed, failing, pending \
                  or empty), notes (new, for you, draft, conflict and on #N, with commas \
                  between), \
                  comments."
)]
struct Args {
    /// Only PRs you opened
    #[arg(short, long)]
    mine: bool,
    /// Only approved PRs
    #[arg(short, long, conflicts_with = "needs_review")]
    approved: bool,
    /// Only PRs that need review
    #[arg(short, long)]
    needs_review: bool,
    /// Only PRs that ask for your review
    #[arg(short = 'w', long)]
    for_you: bool,
    /// Only PRs that changed since you last saw them
    #[arg(short = 'u', long)]
    new: bool,
    /// Only PRs with failing CI
    #[arg(short, long)]
    failing: bool,
    /// Leave out draft PRs
    #[arg(short = 'd', long)]
    hide_drafts: bool,
    /// Filter by words or attributes (e.g. -author:renovate -draft:true); prefix with - to exclude
    #[arg(
        long,
        value_name = "WORDS",
        default_value = "",
        allow_hyphen_values = true
    )]
    text: String,
    /// Group by repo or author
    #[arg(short, long, value_enum, default_value_t = Group::Repo)]
    group: Group,
    /// Send desktop notifications, as `notify = true` in the config file and b in the TUI do
    #[arg(long, overrides_with = "no_notify")]
    notify: bool,
    /// Don't send desktop notifications, whatever the config file says
    #[arg(long, overrides_with = "notify")]
    no_notify: bool,
    /// Allow changes on the hosts, such as the review requests that v makes, as `writes = true`
    /// in the config file does
    #[arg(long, overrides_with = "no_writes")]
    writes: bool,
    /// Don't change anything on the hosts, whatever the config file says
    #[arg(long, overrides_with = "writes")]
    no_writes: bool,
    /// Ask before q quits, as `confirm_quit = true` in the config file does
    #[arg(long, overrides_with = "no_confirm_quit")]
    confirm_quit: bool,
    /// Let q quit at once, whatever the config file says
    #[arg(long, overrides_with = "confirm_quit")]
    no_confirm_quit: bool,
    /// Seconds between reloads
    #[arg(short, long, value_name = "SECONDS", default_value_t = 60,
          value_parser = clap::value_parser!(u64).range(1..))]
    interval: u64,
    /// Search GitHub with these qualifiers, such as "org:rust-lang", through gh's login, which is
    /// deprecated (more than once for more searches)
    #[arg(long, value_name = "QUERY")]
    github: Vec<String>,
    /// Show the PRs this tea login can see on Forgejo or Gitea; deprecated, as are all tea
    /// logins (more than once for more logins)
    #[arg(long, value_name = "LOGIN")]
    forgejo: Vec<String>,
    /// Show Forgejo or Gitea PRs through gt's credentials for this instance (repeatable)
    #[arg(long, value_name = "URL")]
    gt: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_accepts_exclusions_without_treating_them_as_flags() {
        let args = Args::try_parse_from([
            "open_prs",
            "--text",
            "-author:renovate -draft:true",
            "--hide-drafts",
        ])
        .unwrap();
        assert_eq!(args.text, "-author:renovate -draft:true");
        assert!(args.hide_drafts);
    }
}

fn main() -> ExitCode {
    let args = Args::parse();
    let filter = Filter {
        mine: args.mine,
        status: if args.approved {
            Some(Status::Approved)
        } else if args.needs_review {
            Some(Status::Needs)
        } else {
            None
        },
        for_you: args.for_you,
        new: args.new,
        failing: args.failing,
        hide_drafts: args.hide_drafts,
        text: args.text,
    };
    let config = match config::load(&args.github, &args.forgejo, &args.gt) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("open_prs: {e:#}");
            return ExitCode::from(2);
        }
    };

    // gh and tea must not get the variables that hold the sources' tokens
    token::note_vars(&config.sources);

    let seen = match Seen::load(seen::path()) {
        Ok(seen) => seen,
        Err(e) => {
            eprintln!("open_prs: {e:#}");
            return ExitCode::from(2);
        }
    };

    if !io::stdout().is_terminal() {
        if let Some(message) = config::deprecated(&config.sources) {
            eprintln!(
                "open_prs: warning: {message} Give each source auth = \"token\"; see Tokens in \
                 the README."
            );
        }
        return plain(&config.sources, &filter, args.group, &seen);
    }
    let options = app::Options {
        filter,
        group: args.group,
        interval: Duration::from_secs(args.interval),
        notify: !args.no_notify && (args.notify || config.settings.notify),
        writes: !args.no_writes && (args.writes || config.settings.writes),
        confirm_quit: !args.no_confirm_quit && (args.confirm_quit || config.settings.confirm_quit),
    };
    match app::run(options, config.sources, config.origin, seen) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("open_prs: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn plain(sources: &[Source], filter: &Filter, group: Group, seen: &Seen) -> ExitCode {
    let results: Vec<_> = thread::scope(|s| {
        let handles: Vec<_> = sources
            .iter()
            .map(|source| s.spawn(move || sources::fetch(source)))
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    let mut prs = Vec::new();
    let mut code = ExitCode::SUCCESS;
    for (source, result) in sources.iter().zip(results) {
        match result {
            Ok(found) => prs.extend(found.into_iter().map(|mut p| {
                p.new = seen.is_new(&p);
                p
            })),
            Err(e) => {
                eprintln!("open_prs: {}: {e:#}", source.name());
                code = ExitCode::FAILURE;
            }
        }
    }

    let mut out = io::stdout().lock();
    for p in pick(&prs, filter, group) {
        let number = p.number.to_string();
        let notes: Vec<_> = p.notes().into_iter().map(Note::label).collect();
        let notes = notes.join(",");
        // New columns go last, so the ones before them stay where they were
        let comments = p.comments.to_string();
        let fields: [&str; 10] = [
            &p.host,
            &p.repo,
            &number,
            p.status.label(),
            &p.author,
            &p.title,
            &p.url,
            p.ci.map_or("", Ci::label),
            &notes,
            &comments,
        ];
        // Stop quietly when the reader goes away, as with `| head`
        if writeln!(out, "{}", fields.join("\t")).is_err() {
            break;
        }
    }
    code
}
