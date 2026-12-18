//! `yard context`: the Yards yard knows, each an address and a token kept in a file of its own
//! (`tokens/<name>` beside the config, mode 0600). A token is read from standard input or a
//! token file, never from an argument, and never shown.

use std::{io::Read, path::PathBuf};

use clap::Subcommand;

use crate::{
    conn::{self, Config, Context, Token},
    fail::{Fail, R, exit},
    out::Out,
};

#[derive(Subcommand)]
pub enum ContextCmd {
    /// Add a Yard (or replace one), reading its token from standard input or --token-file.
    #[command(after_help = "Example:\n  yard context add kind --api http://127.0.0.1:7300 < .tmp/kind/tokens/full")]
    Add {
        /// A name for it: kind, prod, …
        name: String,
        /// The API's address (https://, or http:// on this machine).
        #[arg(long, value_name = "URL")]
        api: String,
        /// Read the token from this file instead of standard input. It's copied.
        #[arg(long, value_name = "PATH")]
        token_file: Option<PathBuf>,
        /// Don't make it the current context.
        #[arg(long)]
        no_use: bool,
    },
    /// Make a context the current one.
    #[command(after_help = "Example:\n  yard context use kind")]
    Use {
        /// The context.
        name: String,
    },
    /// The contexts, and which is current.
    #[command(after_help = "Example:\n  yard context ls")]
    Ls,
    /// Forget a context, and delete its token file.
    #[command(after_help = "Example:\n  yard context rm kind")]
    Rm {
        /// The context.
        name: String,
    },
}

pub async fn run(cmd: &ContextCmd, out: &Out, insecure_http: bool) -> R<i32> {
    let dir = conn::config_dir()?;
    let mut config = Config::load(&dir)?;
    match cmd {
        ContextCmd::Add { name, api, token_file, no_use } => {
            conn::check_context_name(name)?;
            let api = conn::check_api(api, insecure_http)?;
            let token = match token_file {
                Some(p) => conn::read_token_file(p)?,
                None => {
                    if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                        eprintln!("Paste the token and press Enter, then Ctrl-D:");
                    }
                    let mut s = String::new();
                    std::io::stdin().lock().take(4096).read_to_string(&mut s).map_err(|e| Fail::new(format!("can't read the token from standard input: {e}")))?;
                    Token::parse(&s, "standard input")?
                }
            };
            let path = conn::store_token(&dir, name, &token)?;
            config.contexts.insert(name.clone(), Context { api: api.clone() });
            if !no_use || config.current.is_none() {
                config.current = Some(name.clone());
            }
            config.save(&dir)?;
            out.progress(format!("context {name}: {api}, its token in {} (mode 0600)", path.display()));
        }
        ContextCmd::Use { name } => {
            if !config.contexts.contains_key(name) {
                return Err(Fail::new(format!("there's no context {name:?}: see yard context ls")));
            }
            config.current = Some(name.clone());
            config.save(&dir)?;
            out.progress(format!("using context {name}"));
        }
        ContextCmd::Ls => {
            let rows: Vec<Vec<String>> =
                config.contexts.iter().map(|(n, c)| vec![if config.current.as_deref() == Some(n) { "*".into() } else { String::new() }, n.clone(), c.api.clone()]).collect();
            if out.json() {
                let v: Vec<serde_json::Value> =
                    config.contexts.iter().map(|(n, c)| serde_json::json!({"name": n, "api": c.api, "current": config.current.as_deref() == Some(n)})).collect();
                out.line(serde_json::to_string(&v).expect("JSON"));
            } else if rows.is_empty() {
                out.progress("no contexts yet. Add one: yard context add NAME --api URL < TOKEN-FILE");
            } else {
                out.table(&["", "NAME", "API"], &rows);
            }
        }
        ContextCmd::Rm { name } => {
            if config.contexts.remove(name).is_none() {
                return Err(Fail::new(format!("there's no context {name:?}")));
            }
            if config.current.as_deref() == Some(name) {
                config.current = None;
            }
            config.save(&dir)?;
            let token = Config::token_path(&dir, name);
            if let Err(e) = std::fs::remove_file(&token)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(Fail::new(format!("forgot {name}, but couldn't delete its token file {}: {e}", token.display())));
            }
            out.progress(format!("context {name} forgotten, and its token file deleted"));
        }
    }
    Ok(exit::OK)
}
