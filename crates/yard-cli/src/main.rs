//! `yard`: the command line for a Yard, through API v0 and nothing else.

// The doc comments on the commands and their options are the help yard prints, plain text for a
// terminal: `yard/<id>` there is a branch's name, not an HTML tag.
#![allow(rustdoc::invalid_html_tags)]

mod api;
mod clean;
mod conn;
mod context;
mod deckhand;
mod events;
mod fail;
mod git;
mod out;
mod proxy;
mod sandbox;
mod task;
mod watch;

use std::{ffi::OsString, path::PathBuf, time::Instant};

use clap::{ArgGroup, Args, CommandFactory, Parser, Subcommand};
use yard_types::{AgentName, Duration, FileKey, GitRef, LabelSelector, Limit, RepoName, SandboxName, TaskId, TemplateName};

use crate::{
    api::Api,
    conn::ConnArgs,
    fail::{Fail, R, exit},
    out::{Format, Out},
};

const EXIT_CODES: &str = "\
Exit codes:
  0    done: it did what was asked (for run and task --follow: the task is done)
  1    an error: the API refused (yard: <message> (<code>)), or it couldn't be reached
  2    the command line was wrong
  3    what was waited for failed: a task failed, or a sandbox failed while up waited
  4    the task was canceled
  5    gave up waiting (--timeout, or the API gone too long); what was waited for carries on
  130  Ctrl-C; what was waited for carries on

Connecting: --api URL, else YARD_API, else the current context. The token: --token-file PATH,
else YARD_TOKEN_FILE, else YARD_TOKEN, else the current context. There's no --token: a token
never goes in an argument.";

/// The command line for a Yard: sandboxes, tasks and their code, through API v0 alone.
/// The heading the options every command takes go under, after the command's own.
const CONNECTION: &str = "Connection and output";

#[derive(Parser)]
#[command(name = "yard", version, after_long_help = EXIT_CODES, after_help = "Exit codes and how yard finds the API: yard --help")]
struct Cli {
    /// The API's address (else YARD_API, else the current context).
    #[arg(long, global = true, help_heading = CONNECTION, value_name = "URL")]
    api: Option<String>,
    /// A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN, the context).
    #[arg(long, global = true, help_heading = CONNECTION, value_name = "PATH")]
    token_file: Option<PathBuf>,
    /// The context to use (else YARD_CONTEXT, else the current one).
    #[arg(long, global = true, help_heading = CONNECTION, value_name = "NAME")]
    context: Option<String>,
    /// Allow plain HTTP to an address that isn't this machine. A token sent so can be taken.
    #[arg(long, global = true, help_heading = CONNECTION)]
    insecure_http: bool,
    /// table for people; json for the API's answer exactly as it came.
    #[arg(short, long, global = true, help_heading = CONNECTION, value_enum, default_value_t = Format::Table)]
    output: Format,
    /// Show each request's method, address and answer on standard error (never a header).
    #[arg(short, long, global = true, help_heading = CONNECTION)]
    verbose: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// The templates this token's tenant may use.
    #[command(after_help = "Example:\n  yard templates")]
    Templates,
    /// Make a sandbox (or take the one there) and wait until it's ready.
    #[command(after_help = "Example:\n  yard up sb1 --template rex-claude --idle 30m --label team=infra")]
    Up(UpArgs),
    /// The sandboxes.
    #[command(after_help = "Example:\n  yard ls --label team=infra")]
    Ls {
        /// Only those with this label (k=v). Give it again, and all must match.
        #[arg(long = "label", value_name = "K=V")]
        labels: Vec<LabelSelector>,
    },
    /// One sandbox, in full.
    #[command(after_help = "Example:\n  yard get sb1 -o json")]
    Get {
        /// The sandbox.
        name: SandboxName,
    },
    /// Pause a sandbox: its pod goes, its volume and its place stay.
    #[command(after_help = "Example:\n  yard pause sb1")]
    Pause {
        /// The sandbox.
        name: SandboxName,
    },
    /// Bring back a paused, released or failed sandbox.
    #[command(after_help = "Example:\n  yard resume sb1 --wait --timeout 5m")]
    Resume {
        /// The sandbox.
        name: SandboxName,
        /// Wait until it's ready.
        #[arg(long)]
        wait: bool,
        /// With --wait: give up after this long (90s, 15m, 2h).
        #[arg(long, value_name = "D", requires = "wait")]
        timeout: Option<Duration>,
    },
    /// Release a sandbox, keeping its volume (--keep), or delete it with its volume (--delete).
    #[command(group(ArgGroup::new("volume").required(true).args(["keep", "delete"])), after_help = "Example:\n  yard rm sb1 --keep")]
    Rm {
        /// The sandbox.
        name: SandboxName,
        /// Release it: no pod, its volume kept, its place given up. A resume brings it back.
        #[arg(long)]
        keep: bool,
        /// Delete it, volume and all.
        #[arg(long)]
        delete: bool,
    },
    /// Replace one of a sandbox's files (a model token rotated). - reads standard input.
    #[command(after_help = "Example:\n  yard file sb1 token ~/.secrets/model-token")]
    File {
        /// The sandbox.
        name: SandboxName,
        /// One of its template's file slots.
        key: FileKey,
        /// A local file, or - for standard input.
        path: String,
    },
    /// Change a sandbox's annotations: k=v sets one, k- removes one.
    #[command(after_help = "Example:\n  yard annotate sb1 owner=infra note-")]
    Annotate {
        /// The sandbox.
        name: SandboxName,
        /// k=v sets an annotation; k- removes one.
        #[arg(required = true, value_name = "K=V|K-")]
        changes: Vec<String>,
    },
    /// The events: one poll, or --follow to keep watching.
    #[command(after_help = "Example:\n  yard events --follow --label team=infra")]
    Events(events::EventsArgs),
    /// Give an agent a prompt in a sandbox, and follow the task to its end.
    #[command(after_help = "Example:\n  yard run 'Fix the failing test in src/lib.rs' --repo . --template rex-claude --fetch\n\n\
Exit codes: 0 done, 3 failed, 4 canceled, 5 gave up waiting, 130 Ctrl-C (the task carries on).")]
    Run(RunArgs),
    /// The tasks.
    #[command(after_help = "Example:\n  yard tasks --sandbox sb1")]
    Tasks {
        /// Only this sandbox's.
        #[arg(long)]
        sandbox: Option<SandboxName>,
        /// Only those with this label (k=v). Give it again, and all must match.
        #[arg(long = "label", value_name = "K=V")]
        labels: Vec<LabelSelector>,
    },
    /// One task; --follow follows it to its end, as run does.
    #[command(after_help = "Example:\n  yard task fix-tests --follow")]
    Task {
        /// The task's ID.
        id: TaskId,
        /// Follow it to its end. Exits as run does.
        #[arg(long)]
        follow: bool,
        /// With --follow: give up after this long (90s, 15m, 2h).
        #[arg(long, value_name = "D")]
        timeout: Option<Duration>,
    },
    /// Cancel a task: never delivered if it hadn't been, else its agent is interrupted.
    #[command(after_help = "Example:\n  yard cancel fix-tests")]
    Cancel {
        /// The task's ID.
        id: TaskId,
    },
    /// Put a local clone in a sandbox, as a git bundle: its checked-out branch, and others only
    /// when named.
    #[command(after_help = "Example:\n  yard push sb1 . --as app --branch fix-parser")]
    Push {
        /// The sandbox.
        name: SandboxName,
        /// The clone (default: here).
        path: Option<PathBuf>,
        /// Its name in the sandbox (~/work/<repo>); default: the clone's directory name.
        #[arg(long = "as", value_name = "REPO")]
        repo: Option<RepoName>,
        #[command(flatten)]
        branches: git::Branches,
    },
    /// Bring a task's commits back, onto the branch yard/<id> in a local clone.
    #[command(after_help = "Example:\n  yard fetch fix-tests .")]
    Fetch {
        /// The task's ID.
        id: TaskId,
        /// The clone (default: here). Its checked-out branch and working tree are left alone.
        path: Option<PathBuf>,
    },
    /// A sandbox's container logs.
    #[command(after_help = "Example:\n  yard logs sb1 --container deckhand --tail 100")]
    Logs {
        /// The sandbox.
        name: SandboxName,
        /// rex, Rex's server; or deckhand, which delivers tasks and reads screens.
        #[arg(long, value_enum, default_value = "rex")]
        container: sandbox::Container,
        /// The last N lines (at most 5000).
        #[arg(long, value_name = "N")]
        tail: Option<u32>,
        /// Each line as its container wrote it, escape sequences and all. Without it, control and
        /// bidi characters show as symbols (ESC as ␛), since a sandbox's program writes these lines.
        #[arg(long)]
        raw: bool,
    },
    /// What a sandbox reached and what it was refused, newest last.
    #[command(after_help = "Example:\n  yard egress sb1 --tail 20")]
    Egress {
        /// The sandbox.
        name: SandboxName,
        /// The last N decisions (at most 5000).
        #[arg(long, value_name = "N")]
        tail: Option<u32>,
    },
    /// Serve a sandbox's Rex on this machine's loopback, with the token added, until Ctrl-C.
    #[command(after_help = "Example:\n  yard attach sb1\n  rex -S 127.0.0.1:PORT ls      # in another terminal, with the address it prints")]
    Attach {
        /// The sandbox.
        name: SandboxName,
        /// The port to listen on (default: one the system picks).
        #[arg(long)]
        port: Option<u16>,
    },
    /// Run the local rex CLI against a sandbox's Rex, for one command.
    #[command(after_help = "Example:\n  yard rex sb1 ls")]
    Rex {
        /// The sandbox.
        name: SandboxName,
        /// The rex command and its arguments.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "ARGS")]
        args: Vec<OsString>,
    },
    /// An agent's screen in a sandbox: a task's, or the only agent's.
    #[command(after_help = "Example:\n  yard screen sb1 --task fix-tests --lines 40")]
    Screen {
        /// The sandbox.
        name: SandboxName,
        /// The task whose agent to show.
        #[arg(long)]
        task: Option<TaskId>,
        /// How many of the screen's last lines.
        #[arg(long, default_value_t = 30)]
        lines: usize,
    },
    /// Type at an agent's empty prompt in a sandbox. - reads standard input.
    ///
    /// Anything else on its screen (a sign-in, a dialog deckhand doesn't close, text in its input
    /// box, work under way) is refused, and yard says why. A dialog is answered in the agent's own
    /// terminal instead: send the key it asks for to its task's session, yard rex NAME send-key -s
    /// 'task ID' KEY, or the same with rex -S on yard attach's address.
    #[command(after_help = "Example:\n  yard say sb1 --task fix-tests 'Yes, go ahead'")]
    Say {
        /// The sandbox.
        name: SandboxName,
        /// What to type, or - for standard input.
        text: String,
        /// The task whose agent to type to.
        #[arg(long)]
        task: Option<TaskId>,
    },
    /// The Yards yard knows: their addresses, and tokens kept in files of their own.
    #[command(subcommand, after_help = "Example:\n  yard context add kind --api http://127.0.0.1:7300 < .tmp/kind/tokens/full")]
    Context(context::ContextCmd),
    /// yard's version.
    #[command(after_help = "Example:\n  yard version")]
    Version,
    /// A completion script for a shell.
    #[command(after_help = "Example:\n  yard completions zsh > ~/.zfunc/_yard")]
    Completions {
        /// The shell.
        shell: clap_complete::Shell,
    },
}

#[derive(Args)]
pub struct UpArgs {
    pub name: SandboxName,
    /// The template (default: the tenant's only one, if it has one).
    #[arg(long)]
    pub template: Option<TemplateName>,
    /// Pause it after this long idle (15m, 2h, or never).
    #[arg(long, value_name = "D")]
    pub idle: Option<Limit>,
    /// Keep it this long once released or failed (default 7d).
    #[arg(long, value_name = "D")]
    pub ttl: Option<Limit>,
    /// A label (k=v), fixed once it's made. Give it again for more.
    #[arg(long = "label", value_name = "K=V")]
    pub labels: Vec<String>,
    /// An environment variable (K=V), not for secrets: those are files. Not YARD_* or the proxy
    /// settings, which are Yard's, nor REX_*, which are the template's.
    #[arg(long = "env", value_name = "K=V")]
    pub env: Vec<String>,
    /// A file for one of the template's slots, from a local file.
    #[arg(long = "file", value_name = "KEY=PATH")]
    pub files: Vec<String>,
    /// Don't wait until it's ready.
    #[arg(long)]
    pub no_wait: bool,
    /// Give up waiting after this long (90s, 15m, 2h).
    #[arg(long, value_name = "D")]
    pub timeout: Option<Duration>,
}

#[derive(Args)]
pub struct RunArgs {
    /// The prompt. - (or nothing) reads it from standard input.
    pub prompt: Option<String>,
    /// The sandbox (made if there's none). Default: one of the task's own, named after it.
    #[arg(long)]
    pub sandbox: Option<SandboxName>,
    /// The template for a sandbox it makes (default: the tenant's only one that takes tasks).
    #[arg(long)]
    pub template: Option<TemplateName>,
    /// For a sandbox this run makes: how long it's kept once it's released or failed (7d by
    /// default, or never). One that was there already is left as it is.
    #[arg(long, value_name = "D")]
    pub ttl: Option<Limit>,
    /// A local clone to work on: its checked-out branch goes in as a bundle (with --ref's, and
    /// any --branch), and the agent works on yard/<id>.
    #[arg(long, value_name = "PATH")]
    pub repo: Option<PathBuf>,
    /// The repository's name in the sandbox (default: the clone's directory name).
    #[arg(long = "as", value_name = "REPO", requires = "repo")]
    pub repo_name: Option<RepoName>,
    /// The branch to start from (default: the one checked out). It goes in with the rest.
    #[arg(long = "ref", value_name = "REF", requires = "repo")]
    pub git_ref: Option<GitRef>,
    #[command(flatten)]
    pub branches: git::Branches,
    /// The agent (default: the template's first).
    #[arg(long)]
    pub agent: Option<AgentName>,
    /// The task's ID: give one to make a retry safe. Default: a new one.
    #[arg(long)]
    pub id: Option<TaskId>,
    /// A label for the task (k=v). Give it again for more.
    #[arg(long = "label", value_name = "K=V")]
    pub labels: Vec<String>,
    /// Make the task and stop: don't follow it.
    #[arg(long)]
    pub detach: bool,
    /// Once it's done, bring its commits back onto yard/<id> in the --repo clone.
    #[arg(long, requires = "repo", conflicts_with = "detach")]
    pub fetch: bool,
    /// Give up waiting after this long (90s, 15m, 2h). The task carries on.
    #[arg(long, value_name = "D")]
    pub timeout: Option<Duration>,
}

/// When `--timeout` runs out.
pub fn deadline(timeout: Option<Duration>) -> Option<Instant> {
    timeout.map(|d| Instant::now() + d.std())
}

/// `--token` is refused before anything else reads the line, and without echoing what followed
/// it: the parser's own error would show the value, and that may be a token.
fn refuse_token_argument(args: &[OsString]) -> Option<Fail> {
    let given = args.iter().skip(1).take_while(|a| *a != "--").any(|a| {
        let a = a.to_string_lossy();
        a == "--token" || a.starts_with("--token=")
    });
    given.then(|| {
        Fail::new(
            "there's no --token: a token never goes in an argument, where the process list and your shell's history keep it. \
             Use --token-file PATH (mode 0600), YARD_TOKEN_FILE, YARD_TOKEN, or a context (yard context add)",
        )
        .exit(exit::USAGE)
    })
}

fn main() {
    let args: Vec<OsString> = std::env::args_os().collect();
    if let Some(f) = refuse_token_argument(&args) {
        eprintln!("yard: {f}");
        std::process::exit(f.exit);
    }
    let cli = Cli::parse_from(args);
    let out = Out::new(cli.output);
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("a runtime");
    let code = match rt.block_on(run(cli, &out)) {
        Ok(code) => code,
        Err(f) => {
            eprintln!("{}", out.paint_err(&format!("yard: {f}"), out::Style::Bad));
            f.exit
        }
    };
    rt.shutdown_timeout(std::time::Duration::from_millis(100));
    std::process::exit(code);
}

fn connect(cli: &Cli) -> R<Api> {
    let args = ConnArgs { api: cli.api.clone(), token_file: cli.token_file.clone(), context: cli.context.clone(), insecure_http: cli.insecure_http };
    Api::new(conn::resolve(&args)?, cli.verbose)
}

async fn run(cli: Cli, out: &Out) -> R<i32> {
    match &cli.cmd {
        Cmd::Version => {
            out.line(format!("yard {} (API v0)", env!("CARGO_PKG_VERSION")));
            return Ok(exit::OK);
        }
        Cmd::Completions { shell } => {
            clap_complete::generate(*shell, &mut Cli::command(), "yard", &mut std::io::stdout());
            return Ok(exit::OK);
        }
        Cmd::Context(c) => return context::run(c, out, cli.insecure_http).await,
        _ => {}
    }
    let api = connect(&cli)?;
    let api = &api;
    match cli.cmd {
        Cmd::Templates => sandbox::templates(api, out).await,
        Cmd::Up(a) => sandbox::up(api, out, a).await,
        Cmd::Ls { labels } => sandbox::ls(api, out, &labels).await,
        Cmd::Get { name } => sandbox::get(api, out, &name).await,
        Cmd::Pause { name } => sandbox::act(api, out, &name, "pause").await,
        Cmd::Resume { name, wait, timeout } => sandbox::resume(api, out, &name, wait, deadline(timeout)).await,
        Cmd::Rm { name, keep, .. } => sandbox::rm(api, out, &name, keep).await,
        Cmd::File { name, key, path } => sandbox::file(api, out, &name, &key, &path).await,
        Cmd::Annotate { name, changes } => sandbox::annotate(api, out, &name, &changes).await,
        Cmd::Events(a) => events::run(api, out, a).await,
        Cmd::Run(a) => task::run(api, out, a).await,
        Cmd::Tasks { sandbox, labels } => task::list(api, out, sandbox.as_ref(), &labels).await,
        Cmd::Task { id, follow, timeout } => task::show(api, out, &id, follow, deadline(timeout)).await,
        Cmd::Cancel { id } => task::cancel(api, out, &id).await,
        Cmd::Push { name, path, repo, branches } => git::push(api, out, &name, path.as_deref(), repo, &branches).await.map(|_| exit::OK),
        Cmd::Fetch { id, path } => git::fetch(api, out, &id, path.as_deref()).await.map(|_| exit::OK),
        Cmd::Logs { name, container, tail, raw } => sandbox::logs(api, out, &name, container, tail, raw).await,
        Cmd::Egress { name, tail } => sandbox::egress(api, out, &name, tail).await,
        Cmd::Attach { name, port } => proxy::attach(api, out, &name, port).await,
        Cmd::Rex { name, args } => proxy::rex(api, out, &name, &args).await,
        Cmd::Screen { name, task, lines } => deckhand::screen(api, out, &name, task.as_ref(), lines).await,
        Cmd::Say { name, text, task } => deckhand::say(api, out, &name, task.as_ref(), &text).await,
        Cmd::Version | Cmd::Completions { .. } | Cmd::Context(_) => unreachable!("answered above"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn a_token_argument_is_refused_without_echoing_it() {
        let args = |s: &str| s.split(' ').map(OsString::from).collect::<Vec<_>>();
        let f = refuse_token_argument(&args("yard --token=yard_x_secret_y ls")).unwrap();
        assert!(!f.message.contains("secret"));
        assert!(refuse_token_argument(&args("yard ls --token yard_x")).is_some());
        assert!(refuse_token_argument(&args("yard ls --token-file t")).is_none());
        assert!(refuse_token_argument(&args("yard rex sb1 -- --token")).is_none());
    }
}
