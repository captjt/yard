//! The rules of templates, `PUT`, status, `PATCH`, files and `DELETE`, beyond the action table.

use serde_json::{Value, json};
use yard_types::{ErrorCode, Event, Phase, SandboxEventType, Template, TemplateList, VolumeState};

use super::{R, case};
use crate::{Case, Ctx, Group, ensure, ensure_eq};

const TEMPLATES: &str = "Templates";
const PUT: &str = "Sandboxes, `PUT /v1/sandboxes/{name}`";
const STATUS: &str = "Sandboxes, status";
const PATCH: &str = "Sandboxes, `PATCH /v1/sandboxes/{name}`";
const FILES: &str = "Sandboxes, files";
const DELETE: &str = "Sandboxes, `DELETE /v1/sandboxes/{name}`";
const LIMITS: &str = "Labels and annotations; names; files' 512 KiB";

fn c<F: Fn(Ctx) -> Fut + Send + Sync + 'static, Fut: std::future::Future<Output = R> + Send + 'static>(id: &str, doc: &str, rule: &str, f: F) -> Case {
    case(id, Group::Core, format!("{doc}: {rule}"), f)
}

pub(crate) fn cases() -> Vec<Case> {
    vec![
        c("templates.list-is-the-tenants", TEMPLATES, "GET /v1/templates lists the tenant's allowed templates, and only those", templates_list),
        c("templates.get", TEMPLATES, "GET /v1/templates/{t} answers one, and 404 for one the tenant isn't allowed", templates_get),
        c("put.create", PUT, "201 when it made one, answering the sandbox", put_create),
        c("put.same-spec", PUT, "200 when one is there with the same spec, answering it as it is", put_same_spec),
        c("put.annotations-not-compared", PUT, "the spec is everything but annotations, and a PUT never changes one that exists", put_annotations_not_compared),
        c("put.different-spec", PUT, "409 spec_mismatch when the spec differs, carrying the sandbox as it is", put_different_spec),
        c("put.files-compared", PUT, "each file is compared by its contents, as they are after any file PUT", put_files_compared),
        c("put.ttl-as-sent", PUT, "the spec is compared as sent: a ttl given isn't the same as one left out (a decision of M2's)", put_ttl_as_sent),
        c("put.unknown-template", PUT, "400 unknown_template", put_unknown_template),
        c("put.template-not-allowed", PUT, "403 template_not_allowed for a template the tenant isn't allowed", put_template_not_allowed),
        c("put.bad-names", "Names", "a sandbox's name is a DNS label starting with a letter, at most 63", put_bad_names),
        c("put.unknown-field", PUT, "400 for a field the spec doesn't have (resources isn't one)", put_unknown_field),
        c("put.reserved-keys", LIMITS, "label and annotation keys under yard.dev/ are Yard's: 400", put_reserved_keys),
        c("put.label-value", LIMITS, "a label's value is at most 63 letters, digits, -, _ and .", put_label_value),
        c("put.annotation-too-large", LIMITS, "an annotation's value is at most 4 KiB: 413", put_annotation_too_large),
        c("put.durations", "Durations", "90s, 15m, 2h, 7d or never; anything else is 400", put_durations),
        c("put.reserved-env", PUT, "env can't set Yard's own variables (YARD_*, the proxy's) or Rex's (REX_*, the template's)", put_reserved_env),
        c("put.file-slots", FILES, "files fill the template's slots: a required one missing, or an unknown one, is 400", put_file_slots),
        c("put.files-too-large", FILES, "a sandbox's files are 512 KiB in all: 413", put_files_too_large),
        c("status.fields", STATUS, "uid, revision, phase, generation, volume, labels, annotations, files' keys and revisions (never contents), times", status_fields),
        c("status.list", STATUS, "a list leaves out deleted sandboxes, and a GET still answers one while its record is kept", status_list),
        c("status.label-filters", STATUS, "label filters repeat, and all must match", status_label_filters),
        c("status.times", STATUS, "paused shows when it will be released; released and failed show when they'll be deleted", status_times),
        c("patch.needs-if-match", PATCH, "428 revision_required without If-Match", patch_needs_if_match),
        c("patch.stale", PATCH, "412 revision_mismatch when it has moved on, carrying it with its revision", patch_stale),
        c("patch.sets-and-removes", PATCH, "a value sets an annotation, null removes one; the revision moves, and an updated event carries it", patch_sets_and_removes),
        c("patch.no-change", PATCH, "a patch that changes nothing keeps the revision", patch_no_change),
        c("patch.phase-keeps-revision", PATCH, "only annotation and file changes move the revision, so a pause never costs a client its turn", patch_phase_keeps_revision),
        c("patch.bad", PATCH, "400 for a reserved key, an unknown field or If-Match: *; 413 for a value over 4 KiB", patch_bad),
        c("files.replace", FILES, "PUT …/files/{key} replaces one file: its revision and the sandbox's move, with an updated event", files_replace),
        c("files.same-content", FILES, "the same contents move no revision", files_same_content),
        c("files.if-match", FILES, "If-Match on a file is optional; when given, a stale one is 412", files_if_match),
        c("files.bad", FILES, "400 for a key that isn't a slot; 413 past 512 KiB", files_bad),
        c("delete.needs-volume", DELETE, "volume must be given, keep or delete: 400 without it", delete_needs_volume),
        c("delete.not-found", DELETE, "404 for a name that was never made", delete_not_found),
    ]
}

fn spec_with(cx: &Ctx, template: &str, extra: Value) -> Value {
    let mut s = cx.spec(template);
    for (k, v) in extra.as_object().unwrap() {
        s[k] = v.clone();
    }
    s
}

async fn templates_list(cx: Ctx) -> R {
    let list: TemplateList = serde_json::from_slice(&cx.api().get("/v1/templates").await?.expect(200)?.bytes).map_err(|e| e.to_string())?;
    let names: Vec<&str> = list.templates.iter().map(|t| t.name.as_str()).collect();
    let fx = cx.fx();
    for t in [&fx.basic, &fx.small, &fx.no_tasks, &fx.files, &fx.stuck, &fx.broken, &fx.broken_no_volume] {
        ensure!(names.contains(&t.as_str()), "template {t} is listed: {names:?}");
    }
    ensure!(!names.contains(&fx.not_allowed.as_str()), "template {} isn't the tenant's, so isn't listed", fx.not_allowed);
    let other: TemplateList = serde_json::from_slice(&cx.other().get("/v1/templates").await?.expect(200)?.bytes).map_err(|e| e.to_string())?;
    ensure!(other.templates.iter().any(|t| t.name == fx.not_allowed.as_str()), "the other tenant is allowed {}", fx.not_allowed);
    Ok(())
}

async fn templates_get(cx: Ctx) -> R {
    let fx = cx.fx().clone();
    let t: Template = serde_json::from_slice(&cx.api().get(&format!("/v1/templates/{}", fx.files)).await?.expect(200)?.bytes).map_err(|e| e.to_string())?;
    ensure!(t.files.iter().any(|s| s.key == fx.required_file.as_str() && s.required), "template {} has the required slot {}", fx.files, fx.required_file);
    let n: Template = serde_json::from_slice(&cx.api().get(&format!("/v1/templates/{}", fx.no_tasks)).await?.expect(200)?.bytes).map_err(|e| e.to_string())?;
    ensure!(!n.tasks, "template {} has tasks: false", fx.no_tasks);
    cx.api().get(&format!("/v1/templates/{}", fx.not_allowed)).await?.expect_error(404, ErrorCode::NotFound)?;
    Ok(())
}

async fn put_create(cx: Ctx) -> R {
    let spec = spec_with(&cx, &cx.fx().basic, json!({"annotations": {"example.com/key": "v"}, "env": {"GREETING": "hi"}}));
    let m = cx.create_with(spec).await?;
    let s = &m.sandbox;
    ensure!(!s.uid.is_empty() && !s.revision.as_str().is_empty(), "a uid and a revision");
    ensure!(matches!(s.phase, Phase::Starting | Phase::Queued), "a new sandbox is starting or queued, not {}", s.phase);
    ensure_eq!(s.template.as_str(), cx.fx().basic.as_str(), "its template");
    ensure_eq!(s.annotations.get("example.com/key").map(String::as_str), Some("v"), "its annotations");
    ensure_eq!(s.env.get("GREETING").map(String::as_str), Some("hi"), "its env");
    ensure_eq!(serde_json::to_value(&s.labels).unwrap(), cx.labels(), "its labels");
    Ok(())
}

async fn put_same_spec(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().basic.clone()).await?;
    let s = cx.put(m.name(), m.spec.clone()).await?.expect(200)?.sandbox()?;
    ensure_eq!(s.uid, m.sandbox.uid, "the same sandbox");
    Ok(())
}

async fn put_annotations_not_compared(cx: Ctx) -> R {
    let spec = spec_with(&cx, &cx.fx().basic, json!({"annotations": {"a": "1"}}));
    let m = cx.create_with(spec).await?;
    let again = spec_with(&cx, &cx.fx().basic, json!({"annotations": {"a": "2", "b": "3"}}));
    let s = cx.put(m.name(), again).await?.expect(200)?.sandbox()?;
    ensure_eq!(s.annotations.get("a").map(String::as_str), Some("1"), "a PUT never changes one that exists");
    ensure!(!s.annotations.contains_key("b"), "a PUT never changes one that exists");
    ensure_eq!(s.revision, m.sandbox.revision, "its revision");
    Ok(())
}

async fn put_different_spec(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().basic.clone()).await?;
    for change in [json!({"labels": {"x": "1"}}), json!({"env": {"A": "b"}}), json!({"idle": {"after": "1h"}}), json!({"template": cx.fx().stuck})] {
        let r = cx.put(m.name(), spec_with(&cx, &cx.fx().basic, change.clone())).await?;
        let e = r.expect_error(409, ErrorCode::SpecMismatch)?;
        let s = e.sandbox.ok_or("a 409 carries the sandbox")?;
        ensure_eq!(s.uid, m.sandbox.uid, "the sandbox as it is ({change})");
    }
    Ok(())
}

async fn put_files_compared(cx: Ctx) -> R {
    let file = cx.fx().file.clone();
    let spec = spec_with(&cx, &cx.fx().basic, json!({"files": {file.clone(): "c2VjcmV0"}}));
    let m = cx.create_with(spec.clone()).await?;
    cx.put(m.name(), spec.clone()).await?.expect(200)?;
    let other = spec_with(&cx, &cx.fx().basic, json!({"files": {file.clone(): "b3RoZXI="}}));
    cx.put(m.name(), other).await?.expect_error(409, ErrorCode::SpecMismatch)?;
    // A file PUT changes what the spec is compared against: the retry of the first one no longer matches.
    cx.put_file(m.name(), &file, b"rotated", None).await?.expect(200)?;
    cx.put(m.name(), spec).await?.expect_error(409, ErrorCode::SpecMismatch)?;
    cx.put(m.name(), spec_with(&cx, &cx.fx().basic, json!({"files": {file: "cm90YXRlZA=="}}))).await?.expect(200)?;
    Ok(())
}

async fn put_ttl_as_sent(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().basic.clone()).await?;
    let explicit = spec_with(&cx, &cx.fx().basic, json!({"ttl": m.sandbox.ttl.to_string()}));
    cx.put(m.name(), explicit).await?.expect_error(409, ErrorCode::SpecMismatch)?;
    Ok(())
}

async fn put_unknown_template(cx: Ctx) -> R {
    cx.put(&cx.name(), cx.spec("no-such-template")).await?.expect_error(400, ErrorCode::UnknownTemplate)?;
    Ok(())
}

async fn put_template_not_allowed(cx: Ctx) -> R {
    cx.put(&cx.name(), cx.spec(&cx.fx().not_allowed.clone())).await?.expect_error(403, ErrorCode::TemplateNotAllowed)?;
    Ok(())
}

async fn put_bad_names(cx: Ctx) -> R {
    let long = format!("a{}", "b".repeat(63));
    for name in ["Upper", "under_score", "dot.ted", "-lead", "trail-", "1digit", long.as_str()] {
        cx.put(name, cx.spec(&cx.fx().basic.clone())).await?.expect_error(400, ErrorCode::InvalidRequest)?;
    }
    let longest = format!("c{}", "x".repeat(62));
    cx.put(&longest, cx.spec(&cx.fx().basic.clone())).await?.expect(201)?;
    Ok(())
}

async fn put_unknown_field(cx: Ctx) -> R {
    let spec = spec_with(&cx, &cx.fx().basic, json!({"resources": {"cpu": "1"}}));
    cx.put(&cx.name(), spec).await?.expect_error(400, ErrorCode::InvalidRequest)?;
    Ok(())
}

async fn put_reserved_keys(cx: Ctx) -> R {
    let basic = cx.fx().basic.clone();
    for extra in [json!({"labels": {"yard.dev/x": "1"}}), json!({"annotations": {"yard.dev/x": "1"}}), json!({"labels": {"a.yard.dev/x": "1"}})] {
        cx.put(&cx.name(), spec_with(&cx, &basic, extra)).await?.expect_error(400, ErrorCode::InvalidRequest)?;
    }
    Ok(())
}

async fn put_label_value(cx: Ctx) -> R {
    let basic = cx.fx().basic.clone();
    let key64 = "a".repeat(64);
    for extra in [json!({"labels": {"k": "a".repeat(64)}}), json!({"labels": {"k": "has space"}}), json!({"labels": {"k": "-x"}})] {
        cx.put(&cx.name(), spec_with(&cx, &basic, extra)).await?.expect_error(400, ErrorCode::InvalidRequest)?;
    }
    let keyed = spec_with(&cx, &basic, json!({"labels": {key64: "v"}}));
    cx.put(&cx.name(), keyed).await?.expect_error(400, ErrorCode::InvalidRequest)?;
    cx.put(&cx.name(), spec_with(&cx, &basic, json!({"labels": {"k": "a".repeat(63), "e": ""}}))).await?.expect(201)?;
    Ok(())
}

async fn put_annotation_too_large(cx: Ctx) -> R {
    let basic = cx.fx().basic.clone();
    cx.put(&cx.name(), spec_with(&cx, &basic, json!({"annotations": {"k": "x".repeat(4097)}}))).await?.expect_error(413, ErrorCode::TooLarge)?;
    cx.put(&cx.name(), spec_with(&cx, &basic, json!({"annotations": {"k": "x".repeat(4096)}}))).await?.expect(201)?;
    Ok(())
}

async fn put_durations(cx: Ctx) -> R {
    let basic = cx.fx().basic.clone();
    for bad in ["1w", "1h30m", "0s", "90", "never!", "1.5h", "366d"] {
        cx.put(&cx.name(), spec_with(&cx, &basic, json!({"ttl": bad}))).await?.expect_error(400, ErrorCode::InvalidRequest)?;
    }
    let s = cx.create_with(spec_with(&cx, &basic, json!({"ttl": "120s", "idle": {"after": "never", "release_after": "48h"}}))).await?.sandbox;
    ensure_eq!(s.ttl.to_string(), "2m", "a duration reads back in its largest exact unit");
    ensure_eq!(s.idle.after.to_string(), "never", "never");
    ensure_eq!(s.idle.release_after.to_string(), "2d", "a duration reads back in its largest exact unit");
    Ok(())
}

async fn put_reserved_env(cx: Ctx) -> R {
    let basic = cx.fx().basic.clone();
    for name in ["YARD_SANDBOX", "HTTPS_PROXY", "no_proxy", "REX_MAX_SESSIONS", "rex_config"] {
        cx.put(&cx.name(), spec_with(&cx, &basic, json!({"env": {name: "x"}}))).await?.expect_error(400, ErrorCode::InvalidRequest)?;
    }
    Ok(())
}

async fn put_file_slots(cx: Ctx) -> R {
    let fx = cx.fx().clone();
    cx.put(&cx.name(), cx.spec(&fx.files)).await?.expect_error(400, ErrorCode::InvalidRequest)?;
    cx.put(&cx.name(), spec_with(&cx, &fx.basic, json!({"files": {"not-a-slot": "eA=="}}))).await?.expect_error(400, ErrorCode::InvalidRequest)?;
    cx.put(&cx.name(), spec_with(&cx, &fx.basic, json!({"files": {fx.file.clone(): "not base64!"}}))).await?.expect_error(400, ErrorCode::InvalidRequest)?;
    cx.put(&cx.name(), spec_with(&cx, &fx.files, json!({"files": {fx.required_file.clone(): "eA=="}}))).await?.expect(201)?;
    Ok(())
}

async fn put_files_too_large(cx: Ctx) -> R {
    use base64::Engine as _;
    let big = base64::engine::general_purpose::STANDARD.encode(vec![7u8; 512 * 1024 + 1]);
    let spec = spec_with(&cx, &cx.fx().basic, json!({"files": {cx.fx().file.clone(): big}}));
    cx.put(&cx.name(), spec).await?.expect_error(413, ErrorCode::TooLarge)?;
    Ok(())
}

async fn status_fields(cx: Ctx) -> R {
    let spec = spec_with(&cx, &cx.fx().basic, json!({"files": {cx.fx().file.clone(): "c2VjcmV0"}}));
    let m = cx.create_with(spec).await?;
    let s = cx.wait_phase(m.name(), Phase::Ready).await?;
    ensure!(s.generation >= 1 && s.volume == VolumeState::Kept, "a ready sandbox has had a pod, and has its volume");
    ensure!(s.ready_at.is_some() && s.created_at <= s.phase_at, "its times");
    let raw = cx.api().get(&format!("/v1/sandboxes/{}", m.name())).await?.json()?;
    let file = &raw["files"][0];
    ensure!(file["key"] == cx.fx().file.as_str() && file["revision"].is_string(), "each file's key and revision: {file}");
    ensure!(file.as_object().unwrap().len() == 2, "a file shows only its key and revision, never its contents or hash: {file}");
    ensure!(!raw.to_string().contains("c2VjcmV0"), "a file's contents are never in a sandbox's status");
    Ok(())
}

async fn status_list(cx: Ctx) -> R {
    let a = cx.create(&cx.fx().basic.clone()).await?;
    let b = cx.create(&cx.fx().basic.clone()).await?;
    cx.delete(b.name(), "delete").await?.expect(200)?;
    let v = cx.api().get(&format!("/v1/sandboxes?{}", cx.label_query())).await?.expect(200)?.json()?;
    let names: Vec<&str> = v["sandboxes"].as_array().ok_or("a list of sandboxes")?.iter().filter_map(|s| s["name"].as_str()).collect();
    ensure!(names.contains(&a.name()) && !names.contains(&b.name()), "the list has {} and not the deleted {}: {names:?}", a.name(), b.name());
    ensure!(v["cursor"].is_string(), "a list answers a cursor");
    ensure_eq!(cx.get(b.name()).await?.phase, Phase::Deleted, "a deleted one, by name");
    Ok(())
}

async fn status_label_filters(cx: Ctx) -> R {
    let basic = cx.fx().basic.clone();
    let mut labels = cx.labels();
    labels["team"] = json!("blue");
    let mut spec = cx.spec(&basic);
    spec["labels"] = labels;
    let blue = cx.create_with(spec).await?;
    let plain = cx.create(&basic).await?;
    let list = |q: String| {
        let cx = cx.clone();
        async move {
            let v = cx.api().get(&format!("/v1/sandboxes?{}{q}", cx.label_query())).await?.expect(200)?.json()?;
            Ok::<Vec<String>, String>(v["sandboxes"].as_array().unwrap().iter().filter_map(|s| s["name"].as_str().map(String::from)).collect())
        }
    };
    let all = list(String::new()).await?;
    ensure!(all.contains(&blue.name().to_string()) && all.contains(&plain.name().to_string()), "both, by this case's labels: {all:?}");
    ensure_eq!(list("&label=team%3Dblue".into()).await?, vec![blue.name().to_string()], "all the filters must match");
    ensure_eq!(list("&label=team%3Dred".into()).await?, Vec::<String>::new(), "none match");
    cx.api().get("/v1/sandboxes?label=no-equals").await?.expect_error(400, ErrorCode::InvalidRequest)?;
    Ok(())
}

async fn status_times(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().basic.clone()).await?;
    cx.wait_phase(m.name(), Phase::Ready).await?;
    let p = cx.pause(m.name()).await?.expect(200)?.sandbox()?;
    let release_after = p.idle.release_after.duration().ok_or("basic's release_after isn't never")?;
    ensure_eq!(p.releases_at, Some(p.phase_at.plus(release_after)), "paused: released after idle.release_after");
    let r = cx.delete(m.name(), "keep").await?.expect(200)?.sandbox()?;
    ensure_eq!(r.releases_at, None, "only a paused sandbox will be released");
    ensure_eq!(r.deletes_at, Some(r.phase_at.plus(r.ttl.duration().ok_or("a ttl")?)), "released: deleted after ttl");
    Ok(())
}

async fn patch_needs_if_match(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().basic.clone()).await?;
    cx.patch(m.name(), None, json!({"annotations": {"a": "1"}})).await?.expect_error(428, ErrorCode::RevisionRequired)?;
    Ok(())
}

async fn patch_stale(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().basic.clone()).await?;
    let first = cx.patch(m.name(), Some(m.sandbox.revision.as_str()), json!({"annotations": {"a": "1"}})).await?.expect(200)?.sandbox()?;
    let e = cx.patch(m.name(), Some(m.sandbox.revision.as_str()), json!({"annotations": {"a": "2"}})).await?.expect_error(412, ErrorCode::RevisionMismatch)?;
    let carried = e.sandbox.ok_or("a 412 carries the sandbox, so a client has the new revision without a second read")?;
    ensure_eq!(carried.revision, first.revision, "the revision it carries");
    ensure_eq!(carried.annotations.get("a").map(String::as_str), Some("1"), "the stale patch changed nothing");
    let quoted = format!("\"{}\"", first.revision);
    cx.patch(m.name(), Some(&quoted), json!({"annotations": {"a": "3"}})).await?.expect(200)?;
    Ok(())
}

async fn patch_sets_and_removes(cx: Ctx) -> R {
    let spec = spec_with(&cx, &cx.fx().basic, json!({"annotations": {"keep": "k", "drop": "d"}}));
    let m = cx.create_with(spec).await?;
    let cursor = cx.cursor().await?;
    let s = cx.patch(m.name(), Some(m.sandbox.revision.as_str()), json!({"annotations": {"drop": null, "new": "n"}})).await?.expect(200)?.sandbox()?;
    let keys: Vec<&str> = s.annotations.keys().map(|k| k.as_str()).collect();
    ensure_eq!(keys, vec!["keep", "new"], "the annotations after the patch");
    ensure!(s.revision != m.sandbox.revision, "the revision moves");
    let events = cx.events_until(&cursor, "an updated event", |es| es.iter().any(|e| matches!(e, Event::Sandbox(x) if x.kind == SandboxEventType::Updated))).await?;
    let carried = events.iter().find_map(|e| match e {
        Event::Sandbox(x) if x.kind == SandboxEventType::Updated => Some(x.revision.clone()),
        _ => None,
    });
    ensure_eq!(carried, Some(s.revision), "the updated event carries the new revision");
    Ok(())
}

async fn patch_no_change(cx: Ctx) -> R {
    let spec = spec_with(&cx, &cx.fx().basic, json!({"annotations": {"a": "1"}}));
    let m = cx.create_with(spec).await?;
    let s = cx.patch(m.name(), Some(m.sandbox.revision.as_str()), json!({"annotations": {"a": "1", "gone": null}})).await?.expect(200)?.sandbox()?;
    ensure_eq!(s.revision, m.sandbox.revision, "nothing changed, so the revision didn't move");
    Ok(())
}

async fn patch_phase_keeps_revision(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().basic.clone()).await?;
    cx.wait_phase(m.name(), Phase::Ready).await?;
    cx.pause(m.name()).await?.expect(200)?;
    cx.resume(m.name()).await?.expect(200)?;
    cx.wait_phase(m.name(), Phase::Ready).await?;
    cx.patch(m.name(), Some(m.sandbox.revision.as_str()), json!({"annotations": {"a": "1"}})).await?.expect(200)?;
    Ok(())
}

async fn patch_bad(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().basic.clone()).await?;
    let rev = m.sandbox.revision.to_string();
    cx.patch(m.name(), Some(&rev), json!({"annotations": {"yard.dev/x": "1"}})).await?.expect_error(400, ErrorCode::InvalidRequest)?;
    cx.patch(m.name(), Some(&rev), json!({"labels": {"x": "1"}})).await?.expect_error(400, ErrorCode::InvalidRequest)?;
    cx.patch(m.name(), Some("*"), json!({"annotations": {"a": "1"}})).await?.expect_error(400, ErrorCode::InvalidRequest)?;
    cx.patch(m.name(), Some(&rev), json!({"annotations": {"a": "x".repeat(4097)}})).await?.expect_error(413, ErrorCode::TooLarge)?;
    ensure_eq!(cx.get(m.name()).await?.revision, m.sandbox.revision, "none of them changed anything");
    Ok(())
}

async fn files_replace(cx: Ctx) -> R {
    let key = cx.fx().file.clone();
    let m = cx.create_with(spec_with(&cx, &cx.fx().basic, json!({"files": {key.clone(): "b25l"}}))).await?;
    let before = m.sandbox.files.iter().find(|f| f.key == key.as_str()).ok_or("the file")?.revision.clone();
    let cursor = cx.cursor().await?;
    let s = cx.put_file(m.name(), &key, b"two", None).await?.expect(200)?.sandbox()?;
    let after = s.files.iter().find(|f| f.key == key.as_str()).ok_or("the file")?.revision.clone();
    ensure!(after != before && s.revision != m.sandbox.revision, "the file's revision and the sandbox's move");
    cx.events_until(&cursor, "an updated event", |es| es.iter().any(|e| matches!(e, Event::Sandbox(x) if x.kind == SandboxEventType::Updated && x.revision == s.revision))).await?;
    let again = spec_with(&cx, &cx.fx().basic, json!({"files": {key: "dHdv"}}));
    cx.put(m.name(), again).await?.expect(200)?;
    Ok(())
}

async fn files_same_content(cx: Ctx) -> R {
    let key = cx.fx().file.clone();
    let m = cx.create_with(spec_with(&cx, &cx.fx().basic, json!({"files": {key.clone(): "b25l"}}))).await?;
    let s = cx.put_file(m.name(), &key, b"one", None).await?.expect(200)?.sandbox()?;
    ensure_eq!(s.revision, m.sandbox.revision, "the same contents move nothing");
    ensure_eq!(s.files, m.sandbox.files, "the same contents move nothing");
    Ok(())
}

async fn files_if_match(cx: Ctx) -> R {
    let key = cx.fx().file.clone();
    let m = cx.create_with(spec_with(&cx, &cx.fx().basic, json!({"files": {key.clone(): "b25l"}}))).await?;
    let rev = m.sandbox.files[0].revision.to_string();
    let s = cx.put_file(m.name(), &key, b"two", Some(&rev)).await?.expect(200)?.sandbox()?;
    let e = cx.put_file(m.name(), &key, b"three", Some(&rev)).await?.expect_error(412, ErrorCode::RevisionMismatch)?;
    ensure_eq!(e.sandbox.map(|x| x.revision), Some(s.revision), "a 412 carries the sandbox as it is");
    Ok(())
}

async fn files_bad(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().basic.clone()).await?;
    cx.put_file(m.name(), "not-a-slot", b"x", None).await?.expect_error(400, ErrorCode::InvalidRequest)?;
    cx.put_file(m.name(), &cx.fx().file.clone(), &vec![1u8; 512 * 1024 + 1], None).await?.expect_error(413, ErrorCode::TooLarge)?;
    cx.put_file(m.name(), &cx.fx().file.clone(), &vec![1u8; 512 * 1024], None).await?.expect(200)?;
    Ok(())
}

async fn delete_needs_volume(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().basic.clone()).await?;
    cx.api().delete(&format!("/v1/sandboxes/{}", m.name())).await?.expect_error(400, ErrorCode::InvalidRequest)?;
    cx.delete(m.name(), "maybe").await?.expect_error(400, ErrorCode::InvalidRequest)?;
    ensure!(cx.get(m.name()).await?.phase != Phase::Deleted, "neither deleted it");
    Ok(())
}

async fn delete_not_found(cx: Ctx) -> R {
    cx.delete(&cx.name(), "delete").await?.expect_error(404, ErrorCode::NotFound)?;
    Ok(())
}
