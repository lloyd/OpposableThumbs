//! `thumbs replay`: the tool design bench.  A full bench run spends an hour
//! to say which edit design is better, and most of that is steps the design
//! doesn't touch.  A replay goes to the moments in recorded traces where the
//! model changed a file, rebuilds the files as they were, asks the model
//! again with a different prompt and tool set, and scores the call it makes:
//! one model call per sample instead of a whole task.
//!
//! The history before the point stays as recorded, earlier tool calls and
//! all, so a design whose tools differ meets calls to tools it doesn't have.
//! `--first-change-only` keeps the points with no earlier change, where the
//! history holds only reads and commands.  Earlier `read` results are shown
//! the way the design's own `read` would have shown them, since line and
//! anchor designs can't be used without their labels.

mod design;
mod rebuild;
mod scan;

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, bail};
use clap::{Args, Subcommand};
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::json;
use thumbs_core::{ChatRequest, ChatResponse, Model, Tool, prompt};
use thumbs_proto::EventKind;
use thumbs_tools::design::FILE_TOOLS;
use thumbs_trace::Trace;

use crate::config::{self, ConfigFlags, ModelFlags};
use crate::setup;
use design::{Design, Outcome};
use rebuild::Local;
use scan::Point;

#[derive(Subcommand, Debug)]
pub enum ReplayCmd {
    /// Lists decision points: model calls whose reply changed a file
    Points(PointsArgs),
    /// Asks the model again at each point with each design and scores its calls
    Run(Box<RunArgs>),
}

/// Which points to take.  Traces come from the global --trace-dir.
#[derive(Args, Debug, Clone)]
pub struct Select {
    /// File-changing tools whose calls make a point
    #[arg(long, value_delimiter = ',', default_values_t = FILE_TOOLS.map(String::from))]
    tool: Vec<String>,
    /// Only points with no earlier file-changing call in their session, so
    /// every design sees a history with no edit calls in it
    #[arg(long)]
    first_change_only: bool,
    /// Leave out points after a command that may have changed files
    #[arg(long)]
    pure_only: bool,
    /// Only sessions whose id contains this
    #[arg(long)]
    session: Option<String>,
    /// Only these points, by id (<session>-<seq>)
    #[arg(long, value_delimiter = ',')]
    point: Vec<String>,
    /// At most this many points
    #[arg(long)]
    limit: Option<usize>,
}

#[derive(Args, Debug)]
pub struct PointsArgs {
    #[command(flatten)]
    select: Select,
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug)]
pub struct RunArgs {
    #[command(flatten)]
    select: Select,
    /// Each session's starting files: a Polyglot checkout, a dir with one
    /// subdir per session, or a JSON file mapping session ids to dirs
    #[arg(long)]
    stub_root: PathBuf,
    /// A design: a thumbs config file (system_prompt_file, tool_text_file,
    /// tool_order, [builtins] edit).  Repeat to compare several
    #[arg(long, required = true)]
    design: Vec<PathBuf>,
    /// Model calls per point and design
    #[arg(long, default_value_t = 1)]
    samples: usize,
    /// The output directory: results.jsonl, and a dir of files per point
    #[arg(long)]
    out: PathBuf,
    /// Model calls in flight at once
    #[arg(long, default_value_t = 1)]
    jobs: usize,
    #[arg(long)]
    temperature: Option<f32>,
    /// Rebuild the points and write the requests, but call no model
    #[arg(long)]
    dry_run: bool,
    #[command(flatten)]
    model: ModelFlags,
}

pub async fn replay(cf: &ConfigFlags, cmd: ReplayCmd) -> anyhow::Result<()> {
    match cmd {
        ReplayCmd::Points(a) => points(cf, a),
        ReplayCmd::Run(a) => run(cf, *a, None).await,
    }
}

fn select(dir: &Path, sel: &Select) -> Vec<(Trace, Vec<Point>)> {
    let mut left = sel.limit.unwrap_or(usize::MAX);
    let mut out = Vec::new();
    for trace in thumbs_trace::load_all(dir) {
        if sel
            .session
            .as_ref()
            .is_some_and(|s| !trace.session.contains(s))
        {
            continue;
        }
        let mut found = scan::points(&trace, dir, &sel.tool);
        found.retain(|p| {
            (!sel.first_change_only || p.first_change())
                && (!sel.pure_only || p.impure.is_empty())
                && (sel.point.is_empty() || sel.point.contains(&p.id))
        });
        found.truncate(left);
        left -= found.len();
        if !found.is_empty() {
            out.push((trace, found));
        }
    }
    out.sort_by(|a, b| a.0.session.cmp(&b.0.session));
    out
}

fn points(cf: &ConfigFlags, a: PointsArgs) -> anyhow::Result<()> {
    let s = config::load(cf, &ModelFlags::default())?;
    let found = select(&s.trace_dir, &a.select);
    let all: Vec<&Point> = found.iter().flat_map(|(_, p)| p).collect();
    if a.json {
        for p in &all {
            println!("{}", serde_json::to_string(p)?);
        }
        return Ok(());
    }
    println!(
        "{:<56} {:>3} {:<11} {:<24} {:<4} {:>5} impure",
        "point", "try", "tool", "path", "ok", "first"
    );
    for p in &all {
        let ok = match p.recorded_ok {
            Some(true) => "ok",
            Some(false) => "fail",
            None => "?",
        };
        println!(
            "{:<56} {:>3} {:<11} {:<24} {:<4} {:>5} {}",
            p.id,
            p.attempt,
            p.tool,
            if p.path.is_empty() {
                "-".into()
            } else {
                crate::inspect::clip(&p.path, 24)
            },
            ok,
            if p.first_change() { "yes" } else { "" },
            p.impure.len()
        );
    }
    let first = all.iter().filter(|p| p.first_change()).count();
    let pure = all.iter().filter(|p| p.impure.is_empty()).count();
    println!(
        "{} points in {} sessions under {}: {first} first changes, {pure} pure",
        all.len(),
        found.len(),
        s.trace_dir.display()
    );
    Ok(())
}

/// One line of results.jsonl.
#[derive(Serialize)]
struct Row {
    point: String,
    session: String,
    seq: u64,
    attempt: u32,
    design: String,
    sample: String,
    #[serde(flatten)]
    outcome: Outcome,
    tokens_in: u64,
    tokens_out: u64,
    cached: u64,
    /// Not reported by the model clients yet; part of tokens_out.
    reasoning_tokens: Option<u64>,
    ms: u64,
    finish: String,
    first_change: bool,
    impure: bool,
    drift: bool,
    /// The files after the call, and before it.
    dir: String,
    base: String,
    stub: String,
    tests: Vec<String>,
}

/// What every sample at a point shares.
struct At {
    point: Point,
    cwd: String,
    drift: bool,
    base: PathBuf,
    stub: rebuild::Stub,
}

impl At {
    fn row(&self, design: &str, sample: String, dir: &Path, o: Outcome) -> Row {
        Row {
            point: self.point.id.clone(),
            session: self.point.session.clone(),
            seq: self.point.seq,
            attempt: self.point.attempt,
            design: design.into(),
            sample,
            outcome: o,
            tokens_in: 0,
            tokens_out: 0,
            cached: 0,
            reasoning_tokens: None,
            ms: 0,
            finish: String::new(),
            first_change: self.point.first_change(),
            impure: !self.point.impure.is_empty(),
            drift: self.drift,
            dir: dir.display().to_string(),
            base: self.base.display().to_string(),
            stub: self.stub.dir.display().to_string(),
            tests: self.stub.tests.clone(),
        }
    }
}

struct Job {
    at: Arc<At>,
    design: usize,
    sample: usize,
    req: Arc<ChatRequest>,
}

fn blob_json<T: serde::de::DeserializeOwned>(dir: &Path, r: &str) -> anyhow::Result<T> {
    let text = thumbs_trace::blob(dir, r).with_context(|| format!("missing blob {r}"))?;
    serde_json::from_str(&text).with_context(|| format!("blob {r} doesn't parse"))
}

fn write_json(path: &Path, v: &impl Serialize) -> anyhow::Result<()> {
    std::fs::write(path, serde_json::to_string_pretty(v)?)
        .with_context(|| format!("can't write {}", path.display()))
}

/// `fake` stands in for the configured model, for tests.
async fn run(cf: &ConfigFlags, a: RunArgs, fake: Option<Arc<dyn Model>>) -> anyhow::Result<()> {
    let mut s = config::load(cf, &a.model)?;
    if a.temperature.is_some() {
        s.session.model.temperature = a.temperature;
    }
    let designs = a
        .design
        .iter()
        .map(|p| Design::load(&config::expand(p)))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let mut names: Vec<&str> = designs.iter().map(|d| d.name.as_str()).collect();
    names.sort();
    names.dedup();
    if names.len() < designs.len() || names.contains(&"recorded") {
        bail!("designs need distinct file names, and \"recorded\" is taken");
    }
    let model: Option<Arc<dyn Model>> = if a.dry_run {
        None
    } else if fake.is_some() {
        fake
    } else {
        Some(thumbs_model::from_settings(&setup::model_settings(
            &s.session.model,
        )?)?)
    };
    let trace_dir = s.trace_dir.clone();
    let stub_root = config::expand(&a.stub_root);
    let out = config::expand(&a.out);
    std::fs::create_dir_all(&out)?;
    // Rows name their dirs, and the scorer may run from anywhere.
    let out = std::path::absolute(&out)?;
    let found = select(&trace_dir, &a.select);
    let total: usize = found.iter().map(|(_, p)| p.len()).sum();
    eprintln!(
        "replay: {total} points x {} designs x {} samples",
        designs.len(),
        a.samples
    );
    write_json(
        &out.join("run.json"),
        &json!({
            "trace_dir": trace_dir,
            "stub_root": stub_root,
            "model": s.session.model,
            "samples": a.samples,
            "points": total,
            "designs": designs.iter().map(|d| json!({
                "name": d.name,
                "path": d.path,
                "edit": d.config.builtins.edit,
                "prompt_hash": thumbs_core::trace::sha256_hex(d.template.as_bytes()),
                "tools": d.specs.iter().map(|t| &t.name).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        }),
    )?;
    let mut results = std::fs::File::create(out.join("results.jsonl"))?;
    let mut rows: Vec<Row> = Vec::new();
    let reads: Vec<Option<Arc<dyn Tool>>> = designs.iter().map(|d| d.read.clone()).collect();
    let mut jobs = Vec::new();
    for (trace, points) in &found {
        let Some((cwd, config, date)) = trace.events.iter().find_map(|e| match &e.kind {
            EventKind::SessionOpened { cwd, config, .. } => Some((
                cwd.clone(),
                config.clone(),
                e.at.get(..10).unwrap_or("").to_string(),
            )),
            _ => None,
        }) else {
            eprintln!("replay: {} has no session.opened, skipped", trace.session);
            continue;
        };
        for p in points {
            let stub = match rebuild::find_stub(&stub_root, &p.session) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("replay: {} skipped: {e:#}", p.id);
                    continue;
                }
            };
            let Some(EventKind::ModelCalled { req, resp, .. }) = trace.get(p.seq).map(|e| &e.kind)
            else {
                continue;
            };
            let (req, resp): (ChatRequest, ChatResponse) =
                (blob_json(&trace_dir, req)?, blob_json(&trace_dir, resp)?);
            let pdir = out.join(&p.id);
            let _ = std::fs::remove_dir_all(&pdir);
            let base = pdir.join("base");
            rebuild::copy_dir(&stub.dir, &base)?;
            let rebuilt = rebuild::rebuild(trace, &trace_dir, p.seq, &stub, &base, &reads).await?;
            for d in &rebuilt.drift {
                eprintln!("replay: {}: {d}", p.id);
            }
            write_json(
                &pdir.join("point.json"),
                &json!({"point": p, "drift": rebuilt.drift, "stub": stub.dir, "tests": stub.tests}),
            )?;
            let at = Arc::new(At {
                point: p.clone(),
                cwd: cwd.clone(),
                drift: !rebuilt.drift.is_empty(),
                base: base.clone(),
                stub,
            });
            let rec = pdir.join("recorded");
            rebuild::copy_dir(&base, &rec)?;
            let tools = rebuild::recorded_tools(&config);
            let o = design::evaluate(&resp, &tools, &req.tools, &Local::new(&cwd, &rec)).await;
            let mut row = at.row("recorded", "ref".into(), &rec, o);
            if let Some(EventKind::ModelCalled {
                tokens_in,
                tokens_out,
                cached,
                ms,
                finish,
                ..
            }) = trace.get(p.seq).map(|e| &e.kind)
            {
                (row.tokens_in, row.tokens_out, row.cached, row.ms) =
                    (*tokens_in, *tokens_out, *cached, *ms);
                row.finish = finish.clone();
            }
            writeln!(results, "{}", serde_json::to_string(&row)?)?;
            rows.push(row);
            for (i, d) in designs.iter().enumerate() {
                let shown: HashMap<String, String> = rebuilt
                    .reads
                    .iter()
                    .filter_map(|(id, v)| Some((id.clone(), v.get(i)?.clone()?)))
                    .collect();
                let system = prompt::render(&d.template, &cwd, &date);
                let r = design::request(&req, &system, &d.specs, &shown, &rebuilt.outputs);
                write_json(&pdir.join(format!("{}.request.json", d.name)), &r)?;
                let r = Arc::new(r);
                for k in 1..=a.samples {
                    jobs.push(Job {
                        at: at.clone(),
                        design: i,
                        sample: k,
                        req: r.clone(),
                    });
                }
            }
        }
    }
    if let Some(model) = model {
        let designs = &designs;
        let mut done = futures_util::stream::iter(jobs)
            .map(|job| sample(model.clone(), designs, job))
            .buffer_unordered(a.jobs.max(1));
        while let Some(row) = done.next().await {
            let row = row?;
            eprintln!(
                "replay: {} {} #{}: {} valid={} applied={}{}",
                row.point,
                row.design,
                row.sample,
                row.outcome.tool.as_deref().unwrap_or("-"),
                row.outcome.args_valid,
                row.outcome.applied,
                row.outcome
                    .error
                    .as_deref()
                    .map(|e| format!(" ({})", crate::inspect::clip(e, 80)))
                    .unwrap_or_default()
            );
            writeln!(results, "{}", serde_json::to_string(&row)?)?;
            rows.push(row);
        }
    }
    print!("{}", table(&rows));
    eprintln!("replay: results in {}", out.join("results.jsonl").display());
    Ok(())
}

async fn sample(model: Arc<dyn Model>, designs: &[Design], job: Job) -> anyhow::Result<Row> {
    let d = &designs[job.design];
    let at = &job.at;
    let name = format!("{}-{}", d.name, job.sample);
    let dir = at.base.parent().unwrap_or(&at.base).join(&name);
    rebuild::copy_dir(&at.base, &dir)?;
    let started = Instant::now();
    let reply = model.complete(&job.req, &mut |_| {}).await;
    let ms = started.elapsed().as_millis() as u64;
    let (o, resp) = match reply {
        Ok(resp) => {
            let local = Local::new(&at.cwd, &dir);
            (
                design::evaluate(&resp, &d.tools, &d.specs, &local).await,
                Some(resp),
            )
        }
        Err(e) => (
            Outcome {
                error: Some(format!("model call failed: {e:#}")),
                ..Default::default()
            },
            None,
        ),
    };
    let reply_path = dir.with_extension("json");
    write_json(&reply_path, &resp)?;
    let mut row = at.row(&d.name, job.sample.to_string(), &dir, o);
    row.ms = ms;
    if let Some(r) = resp {
        (row.tokens_in, row.tokens_out, row.cached) =
            (r.usage.prompt, r.usage.completion, r.usage.cached);
        row.finish = r.finish;
    }
    Ok(row)
}

/// Per design: samples, how often the call was well formed and applied,
/// and what it cost.  Test results come from bench/replay_score.py.
fn table(rows: &[Row]) -> String {
    let mut by: BTreeMap<&str, Vec<&Row>> = BTreeMap::new();
    for r in rows {
        by.entry(&r.design).or_default().push(r);
    }
    let mut out = format!(
        "{:<24} {:>7} {:>7} {:>7} {:>9} {:>8}\n",
        "design", "samples", "valid", "applied", "out tok", "ms"
    );
    for (name, rs) in by {
        let n = rs.len() as f64;
        let rate = |f: &dyn Fn(&Row) -> bool| rs.iter().filter(|r| f(r)).count() as f64 / n;
        let mean = |f: &dyn Fn(&Row) -> u64| rs.iter().map(|r| f(r)).sum::<u64>() as f64 / n;
        out.push_str(&format!(
            "{:<24} {:>7} {:>7.2} {:>7.2} {:>9.0} {:>8.0}\n",
            name,
            rs.len(),
            rate(&|r| r.outcome.args_valid),
            rate(&|r| r.outcome.applied),
            mean(&|r| r.tokens_out),
            mean(&|r| r.ms),
        ));
    }
    out
}

#[cfg(test)]
mod tests;
