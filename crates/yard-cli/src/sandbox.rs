//! Templates and sandboxes: `templates`, `up`, `ls`, `get`, `pause`, `resume`, `rm`, `file`,
//! `annotate`.

use std::{collections::BTreeMap, io::Read, time::Instant};

use reqwest::{Method, header};
use yard_types::{
    AnnotationKey, EgressList, EgressVerdict, EnvName, FileContent, FileKey, IdleOverrides, LabelSelector, Labels, LogLines, Phase, Sandbox, SandboxList, SandboxName,
    SandboxPatch, SandboxSpec, Template, TemplateList, TemplateName,
};

use crate::{
    UpArgs,
    api::{Api, Got},
    deadline,
    fail::{Fail, R, exit},
    out::{Out, ago},
    watch::{self, Until},
};

/// How many times `annotate` reads again and retries after a 412.
const PATCH_TRIES: usize = 5;

pub async fn templates(api: &Api, out: &Out) -> R<i32> {
    let got: Got<TemplateList> = api.json(api.get("/v1/templates")).await?;
    if out.json() {
        out.raw(&got.raw);
        return Ok(exit::OK);
    }
    out.table(TEMPLATE_HEADER, &template_rows(&got.value.templates));
    Ok(exit::OK)
}

const TEMPLATE_HEADER: &[&str] = &["NAME", "ISOLATION", "MAX", "TASKS", "AGENTS", "DESCRIPTION"];

fn template_rows(templates: &[Template]) -> Vec<Vec<String>> {
    templates
        .iter()
        .map(|t| {
            let agents: Vec<&str> = t.capabilities.agents.iter().map(|a| a.as_str()).collect();
            vec![
                t.name.to_string(),
                format!("{:?}", t.isolation).to_lowercase(),
                t.max.to_string(),
                if t.tasks { "yes".into() } else { "no".into() },
                if agents.is_empty() { "-".into() } else { agents.join(",") },
                t.description.clone().unwrap_or_default(),
            ]
        })
        .collect()
}

/// The template to make a sandbox from: the one named, or the tenant's only one (that takes
/// tasks, when `for_tasks`). With several, they're shown as `yard templates` shows them, so the
/// reader can choose without another command.
pub async fn pick_template(api: &Api, out: &Out, named: Option<&TemplateName>, for_tasks: bool) -> R<Template> {
    if let Some(t) = named {
        return Ok(api.json::<Template>(api.get(&format!("/v1/templates/{t}"))).await?.value);
    }
    let all = api.json::<TemplateList>(api.get("/v1/templates")).await?.value.templates;
    let fit: Vec<Template> = all.into_iter().filter(|t| !for_tasks || t.tasks).collect();
    match fit.len() {
        1 => Ok(fit.into_iter().next().expect("one")),
        0 => Err(Fail::new(if for_tasks { "this tenant has no template that takes tasks" } else { "this tenant has no templates" })),
        n => {
            out.table_err(TEMPLATE_HEADER, &template_rows(&fit));
            let which = if for_tasks { "that take tasks" } else { "to choose from" };
            Err(Fail::new(format!("there are {n} templates {which}: choose one of those above with --template NAME")).exit(exit::USAGE))
        }
    }
}

fn pairs<'a>(what: &str, items: &'a [String]) -> R<Vec<(&'a str, &'a str)>> {
    items.iter().map(|s| s.split_once('=').ok_or_else(|| Fail::new(format!("{what} {s:?} isn't K=V")).exit(exit::USAGE))).collect()
}

pub fn labels(items: &[String]) -> R<Labels> {
    let mut labels = Labels::new();
    for (k, v) in pairs("--label", items)? {
        let bad = |e: yard_types::ValidationError| Fail::new(format!("--label {k}={v}: {e}")).exit(exit::USAGE);
        labels.insert(k.parse().map_err(bad)?, v.parse().map_err(bad)?);
    }
    Ok(labels)
}

/// A file's bytes: a path, or `-` for standard input.
pub fn read_input(path: &str, limit: usize) -> R<Vec<u8>> {
    let mut buf = Vec::new();
    let r = if path == "-" {
        std::io::stdin().lock().take(limit as u64 + 1).read_to_end(&mut buf)
    } else {
        std::fs::File::open(path).and_then(|f| f.take(limit as u64 + 1).read_to_end(&mut buf))
    };
    r.map_err(|e| Fail::new(format!("can't read {path}: {e}")))?;
    if buf.len() > limit {
        return Err(Fail::new(format!("{path} is over {limit} bytes, the most a sandbox's files may hold together")));
    }
    Ok(buf)
}

/// The spec `up` asks for.
fn spec(a: &UpArgs, template: TemplateName) -> R<SandboxSpec> {
    let mut s = SandboxSpec::new(template);
    s.labels = labels(&a.labels)?;
    for (k, v) in pairs("--env", &a.env)? {
        let k: EnvName = k.parse().map_err(|e| Fail::new(format!("--env {k}: {e}")).exit(exit::USAGE))?;
        s.env.insert(k, v.to_string());
    }
    for (k, path) in pairs("--file", &a.files)? {
        let k: FileKey = k.parse().map_err(|e| Fail::new(format!("--file {k}: {e}")).exit(exit::USAGE))?;
        s.files.insert(k, FileContent(read_input(path, yard_types::MAX_FILES_TOTAL_BYTES)?));
    }
    s.idle = IdleOverrides { after: a.idle, ..Default::default() };
    s.ttl = a.ttl;
    s.validate().map_err(|e| Fail::new(e.to_string()).exit(exit::USAGE))?;
    Ok(s)
}

/// What differs between the spec sent and the sandbox there, as far as its status shows.
pub fn differences(want: &SandboxSpec, there: &Sandbox) -> Vec<String> {
    let mut d = Vec::new();
    if want.template != there.template {
        d.push(format!("it's from template {}, not {}", there.template, want.template));
    }
    let show = |l: &Labels| if l.is_empty() { "none".to_string() } else { l.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(",") };
    if want.labels != there.labels {
        d.push(format!("its labels are {}, not {}", show(&there.labels), show(&want.labels)));
    }
    if want.env != there.env {
        let keys: Vec<String> = want.env.keys().chain(there.env.keys()).filter(|k| want.env.get(*k) != there.env.get(*k)).map(|k| k.to_string()).collect::<Vec<_>>();
        let mut keys = keys;
        keys.dedup();
        d.push(format!("its env differs in {}", keys.join(", ")));
    }
    let want_files: Vec<&str> = want.files.keys().map(|k| k.as_str()).collect();
    let there_files: Vec<&str> = there.files.iter().map(|f| f.key.as_str()).collect();
    if want_files != there_files {
        d.push(format!("it has files [{}], not [{}]", there_files.join(", "), want_files.join(", ")));
    }
    if let Some(a) = want.idle.after
        && a != there.idle.after
    {
        d.push(format!("it pauses after {} idle, not {a}", there.idle.after));
    }
    if let Some(t) = want.ttl
        && t != there.ttl
    {
        d.push(format!("its ttl is {}, not {t}", there.ttl));
    }
    if d.is_empty() {
        d.push(
            "nothing its status shows: a file's contents differ (or one was replaced since), or a ttl or idle time was given when it was made and is left out now, or the other way round"
                .into(),
        );
    }
    d
}

pub async fn up(api: &Api, out: &Out, a: UpArgs) -> R<i32> {
    let name = a.name.clone();
    let template = match &a.template {
        Some(t) => t.clone(),
        None => pick_template(api, out, None, false).await?.name,
    };
    let spec = spec(&a, template)?;
    let put = api.json::<Sandbox>(api.request(Method::PUT, &format!("/v1/sandboxes/{name}")).json(&spec)).await;
    let got = match put {
        Ok(g) => g,
        Err(mut f) if f.is("spec_mismatch") => {
            if let Some((_, body)) = &f.api
                && let Some(there) = &body.sandbox
            {
                f.message =
                    format!("{name} is there with a different spec: {}. Use another name, or remove it first (yard rm {name} --delete)", differences(&spec, there).join("; "));
            }
            return Err(f);
        }
        Err(f) => return Err(f),
    };
    let s = &got.value;
    if got.status == 201 {
        out.progress(format!("{name}: made from {}", s.template));
    } else {
        out.progress(format!("{name}: already there ({})", s.phase));
    }
    if a.no_wait {
        print_one(out, &got);
        return Ok(exit::OK);
    }
    if matches!(s.phase, Phase::Paused | Phase::Released | Phase::Failed) {
        out.progress(format!("{name}: resuming it"));
        api.json::<Sandbox>(api.request(Method::POST, &format!("/v1/sandboxes/{name}/resume"))).await?;
    }
    let ready = watch::sandbox(api, out, &name, Until::Ready, deadline(a.timeout), None).await?;
    print_one(out, &ready);
    Ok(exit::OK)
}

/// One sandbox as a row: what `up`, `pause`, `resume`, `rm` and the rest answer with.
fn print_one(out: &Out, got: &Got<Sandbox>) {
    if out.json() {
        out.raw(&got.raw);
    } else {
        out.table(&["NAME", "PHASE", "REASON", "TEMPLATE", "GEN", "SINCE"], &[row(out, &got.value)]);
    }
}

fn phase_cell(out: &Out, s: &Sandbox) -> String {
    match s.position {
        Some(p) => format!("{} ({p})", out.phase(s.phase)),
        None => out.phase(s.phase),
    }
}

fn row(out: &Out, s: &Sandbox) -> Vec<String> {
    vec![s.name.to_string(), phase_cell(out, s), s.reason.clone().unwrap_or_else(|| "-".into()), s.template.to_string(), s.generation.to_string(), ago(s.phase_at)]
}

fn query(labels: &[LabelSelector]) -> Vec<(&'static str, String)> {
    labels.iter().map(|l| ("label", l.to_string())).collect()
}

pub async fn ls(api: &Api, out: &Out, labels: &[LabelSelector]) -> R<i32> {
    let got: Got<SandboxList> = api.json(api.get("/v1/sandboxes").query(&query(labels))).await?;
    if out.json() {
        out.raw(&got.raw);
    } else {
        let rows: Vec<Vec<String>> = got.value.sandboxes.iter().map(|s| row(out, s)).collect();
        out.table(&["NAME", "PHASE", "REASON", "TEMPLATE", "GEN", "SINCE"], &rows);
    }
    Ok(exit::OK)
}

fn map<K: std::fmt::Display, V: std::fmt::Display>(m: &BTreeMap<K, V>) -> String {
    m.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", ")
}

pub async fn get(api: &Api, out: &Out, name: &SandboxName) -> R<i32> {
    let got: Got<Sandbox> = api.json(api.get(&format!("/v1/sandboxes/{name}"))).await?;
    if out.json() {
        out.raw(&got.raw);
        return Ok(exit::OK);
    }
    let s = &got.value;
    let when = |t: Option<yard_types::Time>| t.map(|t| format!("{t} ({} ago)", ago(t))).unwrap_or_default();
    let ahead = |t: Option<yard_types::Time>| t.map(|t| t.to_string()).unwrap_or_default();
    out.fields(&[
        ("name", s.name.to_string()),
        ("phase", phase_cell(out, s)),
        ("reason", s.reason.clone().unwrap_or_default()),
        ("message", s.message.clone().unwrap_or_default()),
        ("template", s.template.to_string()),
        ("uid", s.uid.clone()),
        ("generation", s.generation.to_string()),
        ("volume", format!("{:?}", s.volume).to_lowercase()),
        ("revision", s.revision.to_string()),
        ("labels", map(&s.labels)),
        ("annotations", map(&s.annotations)),
        ("env", s.env.keys().map(|k| k.to_string()).collect::<Vec<_>>().join(", ")),
        ("files", s.files.iter().map(|f| format!("{} (revision {})", f.key, f.revision)).collect::<Vec<_>>().join(", ")),
        ("repos", s.repos.iter().map(|r| r.to_string()).collect::<Vec<_>>().join(", ")),
        ("idle", format!("pause after {} idle ({} while waiting on a person); release after {} paused", s.idle.after, s.idle.waiting_after, s.idle.release_after)),
        ("ttl", s.ttl.to_string()),
        ("created", when(Some(s.created_at))),
        ("phase since", when(Some(s.phase_at))),
        ("ready at", when(s.ready_at)),
        ("releases at", ahead(s.releases_at)),
        ("deletes at", ahead(s.deletes_at)),
    ]);
    Ok(exit::OK)
}

/// `pause`: a POST that answers the sandbox.
pub async fn act(api: &Api, out: &Out, name: &SandboxName, action: &str) -> R<i32> {
    let got: Got<Sandbox> = api.json(api.request(Method::POST, &format!("/v1/sandboxes/{name}/{action}"))).await?;
    print_one(out, &got);
    Ok(exit::OK)
}

pub async fn resume(api: &Api, out: &Out, name: &SandboxName, wait: bool, deadline: Option<Instant>) -> R<i32> {
    let got: Got<Sandbox> = api.json(api.request(Method::POST, &format!("/v1/sandboxes/{name}/resume"))).await?;
    if !wait {
        print_one(out, &got);
        return Ok(exit::OK);
    }
    let ready = watch::sandbox(api, out, name, Until::Ready, deadline, None).await?;
    print_one(out, &ready);
    Ok(exit::OK)
}

pub async fn rm(api: &Api, out: &Out, name: &SandboxName, keep: bool) -> R<i32> {
    let volume = if keep { "keep" } else { "delete" };
    let got: Got<Sandbox> = api.json(api.request(Method::DELETE, &format!("/v1/sandboxes/{name}")).query(&[("volume", volume)])).await?;
    if keep && !out.json() && got.value.phase == Phase::Released {
        out.progress(format!("{name}: released; its volume is kept until {} (yard resume {name} brings it back)", got.value.deletes_at.map(|t| t.to_string()).unwrap_or_default()));
    }
    print_one(out, &got);
    Ok(exit::OK)
}

pub async fn file(api: &Api, out: &Out, name: &SandboxName, key: &FileKey, path: &str) -> R<i32> {
    let bytes = read_input(path, yard_types::MAX_FILES_TOTAL_BYTES)?;
    let rb = api.request(Method::PUT, &format!("/v1/sandboxes/{name}/files/{key}")).header(header::CONTENT_TYPE, "application/octet-stream").body(bytes);
    let got: Got<Sandbox> = api.json(rb).await?;
    if out.json() {
        out.raw(&got.raw);
    } else {
        let rev = got.value.files.iter().find(|f| &f.key == key).map(|f| f.revision.to_string()).unwrap_or_default();
        out.line(format!("{name}: {key} replaced (file revision {rev}); a running sandbox sees it within about a minute"));
    }
    Ok(exit::OK)
}

/// `k=v` sets an annotation; `k-` removes one.
fn patch(changes: &[String]) -> R<SandboxPatch> {
    let mut p = SandboxPatch::default();
    for c in changes {
        let bad = |e: yard_types::ValidationError| Fail::new(format!("{c:?}: {e}")).exit(exit::USAGE);
        if let Some((k, v)) = c.split_once('=') {
            p.annotations.insert(k.parse::<AnnotationKey>().map_err(bad)?, Some(v.to_string()));
        } else if let Some(k) = c.strip_suffix('-') {
            p.annotations.insert(k.parse::<AnnotationKey>().map_err(bad)?, None);
        } else {
            return Err(Fail::new(format!("{c:?} is neither k=v (set) nor k- (remove)")).exit(exit::USAGE));
        }
    }
    Ok(p)
}

pub async fn annotate(api: &Api, out: &Out, name: &SandboxName, changes: &[String]) -> R<i32> {
    let patch = patch(changes)?;
    let mut revision = api.json::<Sandbox>(api.get(&format!("/v1/sandboxes/{name}"))).await?.value.revision;
    for attempt in 1..=PATCH_TRIES {
        let rb = api.request(Method::PATCH, &format!("/v1/sandboxes/{name}")).header(header::IF_MATCH, format!("\"{revision}\"")).json(&patch);
        match api.json::<Sandbox>(rb).await {
            Ok(got) => {
                if out.json() {
                    out.raw(&got.raw);
                } else {
                    out.line(format!("{name}: annotated (revision {})", got.value.revision));
                }
                return Ok(exit::OK);
            }
            Err(f) if f.is("revision_mismatch") && attempt < PATCH_TRIES => {
                let moved = f.api.as_ref().and_then(|(_, b)| b.sandbox.as_ref()).map(|s| s.revision.clone());
                revision = match moved {
                    Some(r) => r,
                    None => api.json::<Sandbox>(api.get(&format!("/v1/sandboxes/{name}"))).await?.value.revision,
                };
                out.progress(format!("{name}: changed meanwhile; trying again at revision {revision}"));
            }
            Err(f) => return Err(f),
        }
    }
    unreachable!("the last try answers")
}

/// A container a sandbox's log can be read from.
#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Container {
    Rex,
    Deckhand,
}

/// A container's lines: cleaned for a terminal, or with `raw`, as the container wrote them.
pub async fn logs(api: &Api, out: &Out, name: &SandboxName, container: Container, tail: Option<u32>, raw: bool) -> R<i32> {
    let container = match container {
        Container::Rex => "rex",
        Container::Deckhand => "deckhand",
    };
    let mut q = vec![("container", container.to_string())];
    if let Some(n) = tail {
        q.push(("tail", n.to_string()));
    }
    let got: Got<LogLines> = api.json(api.get(&format!("/v1/sandboxes/{name}/logs")).query(&q)).await?;
    if out.json() {
        out.raw(&got.raw);
    } else {
        let lines = if raw { crate::api::as_sent::<LogLines>(&got.raw)?.lines } else { got.value.lines };
        for l in &lines {
            out.line(l);
        }
    }
    Ok(exit::OK)
}

pub async fn egress(api: &Api, out: &Out, name: &SandboxName, tail: Option<u32>) -> R<i32> {
    let q: Vec<(&str, String)> = tail.map(|n| ("tail", n.to_string())).into_iter().collect();
    let got: Got<EgressList> = api.json(api.get(&format!("/v1/sandboxes/{name}/egress")).query(&q)).await?;
    if out.json() {
        out.raw(&got.raw);
        return Ok(exit::OK);
    }
    let rows: Vec<Vec<String>> = got
        .value
        .decisions
        .iter()
        .map(|d| {
            let (verdict, style) = match d.verdict {
                EgressVerdict::Allowed => ("allowed", crate::out::Style::Good),
                EgressVerdict::Denied => ("denied", crate::out::Style::Bad),
                EgressVerdict::Failed => ("failed", crate::out::Style::Busy),
            };
            let target = match d.port {
                Some(p) => format!("{}:{p}", d.host),
                None => d.host.clone(),
            };
            let detail = match (d.bytes_up, d.bytes_down) {
                (Some(up), Some(down)) => format!("{up} B up, {down} B down"),
                _ => d.reason.clone().unwrap_or_default(),
            };
            vec![d.at.to_string(), out.paint(verdict, style), target, detail]
        })
        .collect();
    out.table(&["AT", "VERDICT", "HOST", "DETAIL"], &rows);
    Ok(exit::OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annotation_changes() {
        let p = patch(&["a=1".into(), "b-".into(), "c=x=y".into()]).unwrap();
        assert_eq!(p.annotations.len(), 3);
        assert_eq!(p.annotations[&"c".parse::<AnnotationKey>().unwrap()], Some("x=y".into()));
        assert_eq!(p.annotations[&"b".parse::<AnnotationKey>().unwrap()], None);
        assert!(patch(&["oops".into()]).is_err());
    }
}
