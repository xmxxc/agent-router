pub mod controller;
#[cfg(windows)]
pub mod managed_codex;
mod git_snapshot;
pub mod messages;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
#[cfg(not(target_os = "linux"))]
use std::process::Command;
use std::process::Stdio;
use uuid::Uuid;

#[cfg(target_os = "linux")]
pub mod worker_owner;

mod assignment;
pub(crate) mod backend;
#[cfg(target_os = "linux")]
mod codex_rollout;
#[cfg(target_os = "linux")]
pub mod handoff;
#[cfg(target_os = "linux")]
pub mod herdr;
pub mod host;
#[cfg(target_os = "linux")]
pub mod input;
#[cfg(target_os = "linux")]
pub mod legacy_import;
#[cfg(target_os = "linux")]
mod legacy_tmux;
#[cfg(target_os = "linux")]
pub mod reclaim;
#[cfg(target_os = "linux")]
pub mod resume;
#[cfg(target_os = "linux")]
mod runtime_fault;
#[cfg(target_os = "linux")]
pub(crate) mod startup;
mod view;
#[cfg(target_os = "linux")]
pub(crate) mod workstation;

#[cfg(not(windows))]
pub const DISPATCH_USAGE: &str =
    "wfc dispatch --host {codex,opencode,claude} --task FILE --cwd DIR --report FILE [--backend {bundled,herdr}] [--herdr-endpoint PATH] [--launch-config FILE] [--scope S] [--role R] [--model M] [--effort E] [--label L] [--git] [--network] [--owner-token TOKEN]\n    wfc dispatch --role ROLE --task FILE --cwd DIR [--report FILE] [--scope S] [--owner-token TOKEN] -- PROGRAM [ARG ...]";
#[cfg(windows)]
pub const DISPATCH_USAGE: &str =
    "wfc dispatch --host {codex,opencode} --task FILE [--attach-task] --cwd DIR --report FILE [--backend bundled] [--launch-config FILE] [--scope S] [--role R] [--model M] [--effort E] [--label L] [--git] [--network] [--owner-token TOKEN]\n    --attach-task is for OpenCode only. It sends the task file to the model and keeps its contents in the native chat.\n    wfc dispatch --role ROLE --task FILE --cwd DIR [--report FILE] [--scope S] [--owner-token TOKEN] -- PROGRAM [ARG ...]";
pub const STATUS_USAGE: &str = "wfc status [--dispatch ID | --active]";

pub struct Dispatch<'a> {
    role: Option<&'a str>,
    host: Option<host::Options<'a>>,
    task: &'a Path,
    cwd: &'a Path,
    report: Option<&'a Path>,
    scope: Option<&'a str>,
    owner_token: Option<&'a str>,
    worker: &'a [OsString],
    #[cfg(windows)]
    codex_task: Option<Value>,
}

impl<'a> Dispatch<'a> {
    pub fn parse(args: &'a [OsString]) -> Result<Self> {
        let split = args.iter().position(|v| v == "--");
        let (options, worker) = match split {
            Some(i) => {
                let tail = &args[i + 1..];
                ensure!(
                    tail.first().is_some_and(|v| !v.is_empty()),
                    "missing worker program"
                );
                (&args[..i], tail)
            }
            None => (args, &args[0..0]),
        };
        let mut values = std::collections::BTreeMap::new();
        let mut flags = std::collections::BTreeSet::new();
        let mut it = options.iter();
        while let Some(flag) = it.next() {
            let flag = flag.to_str().context("invalid option")?;
            if matches!(flag, "--git" | "--network") || (cfg!(windows) && flag == "--attach-task") {
                ensure!(flags.insert(flag), "duplicate {flag}");
                continue;
            }
            ensure!(
                matches!(
                    flag,
                    "--role"
                        | "--task"
                        | "--cwd"
                        | "--scope"
                        | "--report"
                        | "--host"
                        | "--backend"
                        | "--label"
                        | "--herdr-endpoint"
                        | "--model"
                        | "--effort"
                        | "--launch-config"
                        | "--owner-token"
                ),
                "unknown dispatch option {flag}"
            );
            let value = it
                .next()
                .filter(|v| {
                    (!v.is_empty() || flag == "--owner-token")
                        && !v.as_encoded_bytes().starts_with(b"--")
                })
                .with_context(|| format!("missing value for {flag}"))?;
            ensure!(values.insert(flag, value).is_none(), "duplicate {flag}");
        }
        let string = |key: &str| {
            values
                .get(key)
                .map(|v| {
                    v.to_str()
                        .with_context(|| format!("invalid UTF-8 for {key}"))
                })
                .transpose()
        };
        let role = string("--role")?;
        let report = values.get("--report").copied().map(Path::new);
        let host = if worker.is_empty() {
            let name = string("--host")?.context("missing --host or worker command")?;
            ensure!(
                matches!(name, "codex" | "opencode" | "claude"),
                "invalid --host"
            );
            #[cfg(windows)]
            ensure!(
                !flags.contains("--attach-task") || name == "opencode",
                "--attach-task requires --host opencode"
            );
            let backend = string("--backend")?.unwrap_or("bundled");
            ensure!(matches!(backend, "bundled" | "herdr"), "invalid --backend");
            let endpoint = string("--herdr-endpoint")?;
            ensure!(
                endpoint.is_none() || backend == "herdr",
                "--herdr-endpoint requires --backend herdr"
            );
            ensure!(report.is_some(), "missing --report");
            Some(host::Options {
                name,
                backend,
                endpoint,
                config: string("--launch-config")?,
                model: string("--model")?,
                effort: string("--effort")?,
                label: string("--label")?,
                git: flags.contains("--git"),
                network: flags.contains("--network"),
                #[cfg(windows)]
                attach_task: flags.contains("--attach-task"),
            })
        } else {
            ensure!(
                role.is_some_and(|r| !r.trim().is_empty()),
                "missing or empty --role"
            );
            ensure!(
                flags.is_empty()
                    && values.keys().all(|k| matches!(
                        *k,
                        "--role" | "--task" | "--cwd" | "--report" | "--scope" | "--owner-token"
                    )),
                "host options require public dispatch without -- PROGRAM"
            );
            None
        };
        Ok(Self {
            role,
            host,
            task: Path::new(values.get("--task").copied().context("missing --task")?),
            cwd: Path::new(values.get("--cwd").copied().context("missing --cwd")?),
            report,
            scope: string("--scope")?,
            owner_token: string("--owner-token")?,
            worker,
            #[cfg(windows)]
            codex_task: None,
        })
    }

    pub fn run(self) -> Result<Value> {
        #[cfg(target_os = "linux")]
        let policy = workstation::configured();
        #[cfg(not(target_os = "linux"))]
        let policy: Option<PathBuf> = None;
        let cwd = self
            .cwd
            .canonicalize()
            .context("resolve worker directory")?;
        ensure!(cwd.is_dir(), "--cwd must name a directory");
        let task = if policy.is_some() {
            std::path::absolute(self.task)?
        } else {
            let task = self.task.canonicalize().context("resolve task file")?;
            ensure!(task.is_file(), "--task must name a file");
            task
        };

        let state = writable_state_dir()?;
        let records = state.join("dispatches");
        let dispatch = format!("d-{}", Uuid::new_v4().simple());
        let attempt = format!("a-{}", Uuid::new_v4().simple());
        let round = 1;
        let scope = host::clean(self.scope.unwrap_or(""));
        let scope = if scope.is_empty() {
            format!("s-{}", Uuid::new_v4().simple())
        } else {
            scope
        };
        let token = controller::token(self.owner_token);
        let authorize =
            || controller::Owners::read(&state)?.require(&scope, token.as_deref(), "dispatch");
        let managed = authorize()?;
        ensure!(
            !managed
                || self
                    .host
                    .as_ref()
                    .is_none_or(|host| host.backend != "herdr"),
            "Herdr dispatch requires an unowned scope"
        );
        let default_report = cwd.join(format!("report-{dispatch}.md"));
        let report = self.report.unwrap_or(&default_report);
        #[cfg(not(target_os = "linux"))]
        ensure!(env::var_os("WFC_WORKSTATION_CONFIG").is_none(), "workstation policy requires Linux");
        let report = if policy.is_some() {
            // An out-of-scope destination must never be created or followed.
            std::path::absolute(report)?
        } else {
            report_destination(report)?
        };
        let report_dir = report
            .parent()
            .and_then(Path::file_name)
            .and_then(OsStr::to_str)
            .unwrap_or("");
        let role = if self.host.is_some() {
            let role = host::clean(self.role.unwrap_or(""));
            if role.is_empty() {
                report_dir
                    .rsplit('-')
                    .next()
                    .filter(|v| !v.is_empty())
                    .unwrap_or("worker")
                    .to_owned()
            } else {
                role
            }
        } else {
            self.role.unwrap().to_owned()
        };
        #[cfg(target_os = "linux")]
        let request = policy.as_ref().zip(self.host.as_ref()).map(|(policy, host)| {
            messages::body_hash(&json!([policy, &scope, &role, &cwd, &task, &report, host.name,
                host.backend, host.config, host.model, host.effort, host.label, host.git, host.network]).to_string())
        });
        #[cfg(target_os = "linux")]
        let (dispatch, attempt) = request.as_ref().map_or((dispatch.clone(), attempt.clone()), |key| {
            let (dispatch, attempt) = key.split_at(32);
            (format!("d-{dispatch}"), format!("a-{attempt}"))
        });
        #[cfg(target_os = "linux")]
        let _request_lock = request.as_ref()
            .map(|key| workstation::request_lock(&state, key)).transpose()?;
        #[cfg(target_os = "linux")]
        let intent = records.join(format!("{dispatch}.workstation-intent"));
        #[cfg(target_os = "linux")]
        let previous = if request.is_some() {
            authorize()?;
            let previous = assignment::workstation_record(&records, &dispatch)?;
            if let Some(prior) = previous.as_ref() {
                ensure!(prior["workstationRequest"] == json!(request) && prior["publicationDiagnostic"].is_null(),
                    "cannot verify original workstation request {dispatch}");
                if prior["attempt"] == attempt && workstation::historically_retired(&state, prior)? {
                    let mut retired = prior.clone();
                    retired["workstationRetired"] = json!(true);
                    return Ok(workstation::initial_result(retired, true));
                }
                if prior["workstationInitial"].is_object() || prior["attempt"] != attempt
                    || prior["create"]["result"] == "accepted"
                {
                    return Ok(workstation::initial_result(prior.clone(), true));
                }
                if workstation::has_launch_intent(&records, &dispatch, prior)? {
                    if prior["create"]["result"] == "definitely-not-sent" {
                        return Ok(workstation::initial_result(prior.clone(), true));
                    }
                    if let Ok(Some(receipt)) = crate::bundled::recover_workstation_create(&state, &dispatch, &prior["attempt"]) {
                        let _ledger = messages::lock_for_publish(&state)?;
                        authorize()?;
                        let recovered = workstation::publish_recovered(&records, &dispatch, prior, receipt)?;
                        return Ok(workstation::initial_result(recovered, true));
                    }
                    return Ok(workstation::initial_result(prior.clone(), true));
                }
                if prior["create"]["result"] == "uncertain" {
                    return Ok(workstation::initial_result(prior.clone(), true));
                }
            } else {
                ensure!(!intent.try_exists()?, "workstation launch intent has no recoverable dispatch {dispatch}");
            }
            previous
        } else {
            None
        };
        let mut record = json!({
            "dispatch": dispatch, "round": round, "attempt": attempt, "role": role,
            "report": report.to_str().context("report path must be UTF-8")?, "scope": scope,
            "task": task.to_str().context("task path must be UTF-8")?,
            "cwd": cwd.to_str().context("worker directory must be UTF-8")?,
        });

        record["created"] = json!(std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs_f64());
        #[cfg(windows)]
        if let Some(task) = &self.codex_task {
            ensure!(!managed, "native Codex delegation requires an unowned scope");
            record["codexTask"] = task.clone();
            record["worker"] = json!({"state":"running"});
        }
        #[cfg(target_os = "linux")]
        if let Some(request) = &request {
            record["workstationRequest"] = json!(request);
            if let Some(prior) = &previous {
                record["created"] = prior["created"].clone();
                let mut history = prior["workstationPreflightHistory"].as_array().cloned().unwrap_or_default();
                if prior["create"]["result"] == "definitely-not-sent" {
                    history.push(prior["create"].clone());
                    if history.len() > 16 {
                        history.remove(0);
                    }
                }
                record["workstationPreflightHistory"] = json!(history);
            }
        }
        #[cfg(target_os = "linux")]
        let record_preflight = |record: &mut Value, failure: &workstation::Preflight| -> Result<()> {
            fs::create_dir_all(&records).context("create dispatch state directory")?;
            record["create"] = json!({"result":"definitely-not-sent","category":failure.category,
                "diagnostic":failure.diagnostic,"dispatch":dispatch,"attempt":attempt,"round":round,
                "scope":scope});
            if request.is_some() {
                record["create"]["startup"] = json!("preflight");
            }
            record["worker"] = json!({"state":"not_started","exit_code":null,"signal":null});
            write_json(&records.join(format!("{dispatch}.json")), record, None)?;
            messages::sync_directory(&records)?;
            Ok(())
        };
        #[cfg(target_os = "linux")]
        let publish_preflight = |record: &mut Value, failure: &workstation::Preflight| -> Result<()> {
            let _ledger = messages::lock_for_publish(&state)?;
            authorize()?;
            record_preflight(record, failure)
        };
        #[cfg(target_os = "linux")]
        if policy.is_some() && self.host.is_none() {
            anyhow::bail!("workstation policy requires Linux bundled Codex dispatch");
        }
        #[cfg(target_os = "linux")]
        let mut _workstation_seat_lock = None;
        let mut launch = if let Some(host) = &self.host {
            let label = host::clean(host.label.unwrap_or(""));
            record["label"] = json!(if label.is_empty() {
                if policy.is_some() { role.clone() } else { host::default_label(&cwd, report_dir) }
            } else {
                label
            });
            record["host"] = json!(host.name);
            record["backend"] = json!(host.backend);
            #[cfg(target_os = "linux")]
            if host.backend == "bundled" && std::env::var_os("WFC_BUNDLED_CGROUP_ROOT").is_none() {
                record["bundledStartupCommit"] = json!(true);
            }
            record["model"] = json!(host.model);
            record["effort"] = json!(host.effort);
            record["git"] = json!(host.git);
            record["network"] = json!(host.network);
            #[cfg(target_os = "linux")]
            {
                let mut preflight = || -> Result<()> {
                    if let Some(policy) = &policy {
                        if host.backend != "bundled" || host.name != "codex" || host.git
                            || host.network || host.config.is_some()
                        {
                            return Err(workstation::failure("workstation_unsupported",
                                "workstations require bundled Codex with the scoped executable and default sandbox options"));
                        }
                        authorize()?;
                        let generation = controller::Owners::read(&state)?.public(&scope)?
                            .unwrap_or(Value::Null)["generation"].clone();
                        let grant = workstation::issue(policy, &state, &report, &record, generation)?;
                        _workstation_seat_lock = Some(grant.lock_seat(&state)?);
                        let task_binding = grant.task_binding(&task)?;
                        if let Some(prior) = previous.as_ref().filter(|row| row["createPending"] == true) {
                            if prior["workstationTask"] != task_binding {
                                return Err(workstation::failure("workstation_task_changed",
                                    "cannot change the task content or inode of an existing reservation"));
                            }
                            ensure!(prior["workstation"] == json!(grant), "cannot change an already reserved workstation grant");
                        }
                        record["workstation"] = json!(grant);
                        record["modelAccess"] = json!("isolated-no-egress");
                        record["workstationTask"] = task_binding;
                        grant.check_available(&state)?;
                        crate::bundled::workstation::preflight(&grant, &record["workstationTask"])?;
                    }
                    Ok(())
                };
                if let Err(error) = preflight() {
                    if let Some(failure) = error.downcast_ref::<workstation::Preflight>() {
                        if previous.as_ref().is_some_and(|row| row["createPending"] == true) {
                            // Preserve the original grant and task for explicit retirement.
                            record["create"] = json!({"result":"definitely-not-sent","category":failure.category,
                                "diagnostic":failure.diagnostic,"startup":"preflight"});
                        } else {
                            publish_preflight(&mut record, failure)?;
                        }
                        return Ok(workstation::initial_result(record, false));
                    }
                    return Err(error.context(format!("dispatch {dispatch} preflight")));
                }
            }
            ensure!(
                cfg!(any(target_os = "linux", windows)),
                "public backend is unavailable on this platform"
            );
            #[cfg(windows)]
            {
                ensure!(
                    host.backend == "bundled" && matches!(host.name, "codex" | "opencode"),
                    "Windows managed dispatch requires bundled Codex or OpenCode"
                );
                if host.attach_task {
                    record["attachTask"] = json!(true);
                }
                record["windowsExecution"] = json!(Uuid::new_v4().simple().to_string());
                record["worker"] = json!({"state":"running"});
            }
            #[cfg(target_os = "linux")]
            if host.backend == "herdr" {
                record["tmux"] = json!(format!("wfc-{dispatch}"));
                let endpoint = host
                    .endpoint
                    .map(PathBuf::from)
                    .or_else(|| {
                        env::var_os("WFC_HERDR_ENDPOINT")
                            .filter(|p| !p.is_empty())
                            .map(PathBuf::from)
                    })
                    .context("Herdr requires --herdr-endpoint or WFC_HERDR_ENDPOINT")?;
                ensure!(
                    endpoint.is_absolute(),
                    "Herdr requires an absolute socket path"
                );
                record["endpoint"] =
                    json!(endpoint.to_str().context("Herdr endpoint must be UTF-8")?);
            }
            match host.prepare(&state, &mut record) {
                Ok(launch) => {
                    #[cfg(target_os = "linux")]
                    if host.backend == "bundled" {
                        if let Err(error) = crate::bundled::require_delegation() {
                            let failure = workstation::Preflight {
                                category: "bundled_delegation_unavailable",
                                diagnostic: format!(
                                    "{error:#}. An isolated worker should report the task to its authorized host controller for dispatch."
                                ),
                            };
                            if request.is_some() && previous.as_ref().is_some_and(|row| row["createPending"] == true) {
                                record["create"] = json!({"result":"definitely-not-sent","category":failure.category,
                                    "diagnostic":failure.diagnostic,"startup":"preflight"});
                            } else {
                                publish_preflight(&mut record, &failure)?;
                            }
                            if request.is_some() {
                                return Ok(workstation::initial_result(record, false));
                            }
                            return Err(anyhow::Error::from(failure).context(format!("dispatch {dispatch} preflight")));
                        }
                    }
                    Some(launch)
                }
                Err(err) => {
                    #[cfg(target_os = "linux")]
                    if let Some(failure) = err.downcast_ref::<host::ScriptUnavailable>() {
                        // Owner changes lock scope then ledger. Herdr must
                        // stay unowned through the same publication boundary.
                        let _scope = (host.backend == "herdr")
                            .then(|| controller::lock_scope(&state, &scope))
                            .transpose()?;
                        let ledger = messages::lock_for_publish(&state)?;
                        let managed = authorize()?;
                        ensure!(
                            host.backend != "herdr" || !managed,
                            "Herdr dispatch requires an unowned scope"
                        );
                        if host.backend == "herdr" {
                            ensure_state_writable(&state)?;
                        }
                        fs::create_dir_all(&records).context("create dispatch state directory")?;
                        record["create"] = json!({"result":"definitely-not-sent","category":failure.category(),
                            "dispatch":dispatch,"attempt":attempt,"round":round,"scope":scope});
                        record["worker"] =
                            json!({"state":"not_started","exit_code":null,"signal":null});
                        write_json(&records.join(format!("{dispatch}.json")), &record, None)?;
                        startup::Startup::new(&state, &dispatch, &attempt, None)
                            .script_unavailable(*failure, ledger);
                    }
                    return Err(err);
                }
            }
        } else {
            None
        };
        fs::create_dir_all(&records).context("create dispatch state directory")?;
        #[cfg(target_os = "linux")]
        {
            record["worker"] = json!({"state":"running"});
        }

        // Herdr R1 checkpoints the assignment before its first remote effect.
        #[cfg(target_os = "linux")]
        if record["backend"] == "herdr" {
            let _scope = controller::lock_scope(&state, &scope)?;
            ensure!(!authorize()?, "Herdr dispatch requires an unowned scope");
            let mut launch = launch.context("missing Herdr launch")?;
            bind_worker_callback(&mut record, Some(&mut launch));
            let mut output = herdr::create(&state, &record, launch)?;
            output
                .as_object_mut()
                .unwrap()
                .remove(controller::CALLBACK_HASH);
            return Ok(output);
        }

        #[cfg(target_os = "linux")]
        let opencode_opening = record["opencodeOpening"].is_object();
        let (pending, callback) = {
            #[cfg(target_os = "linux")]
            let private_ledger = opencode_opening
                .then(|| messages::lock_for_private_publish(&state))
                .transpose()?;
            #[cfg(target_os = "linux")]
            let _ledger = private_ledger
                .is_none()
                .then(|| messages::lock_for_publish(&state))
                .transpose()?;
            #[cfg(not(target_os = "linux"))]
            let _ledger = messages::lock_for_publish(&state)?;
            let managed = authorize()?;
            #[cfg(windows)]
            ensure!(!managed || self.codex_task.is_none(), "Codex task scope changed owner");
            // Raw commands on unowned scopes can still act as controllers,
            // including dispatching their own workers.
            let callback = (managed || launch.is_some())
                .then(|| bind_worker_callback(&mut record, launch.as_mut()));
            #[cfg(target_os = "linux")]
            let pending = if request.is_some() {
                let pending = records.join(format!("{dispatch}.pending"));
                // The per-request lock excludes writers. Without a durable
                // intent, no backend effect could follow this reservation.
                ensure!(!intent.try_exists()?, "workstation launch already attempted");
                write_json(&pending, &record, None)?;
                messages::sync_directory(&records)?;
                if previous.is_some() {
                    match fs::remove_file(records.join(format!("{dispatch}.json"))) {
                        Ok(()) => messages::sync_directory(&records)?,
                        Err(error) if error.kind() == ErrorKind::NotFound => (),
                        Err(error) => return Err(error.into()),
                    }
                }
                pending
            } else {
                assignment::reserve(&records, &dispatch, &record)?
            };
            #[cfg(not(target_os = "linux"))]
            let pending = assignment::reserve(&records, &dispatch, &record)?;
            #[cfg(windows)]
            if self.codex_task.is_some() {
                // The caller already owns the foreground relay. Publish before
                // starting the native thread, including for a failed first turn.
                fs::rename(&pending, records.join(format!("{dispatch}.json")))?;
                return Ok(record);
            }
            #[cfg(target_os = "linux")]
            let claim = || -> Result<()> {
                let Some(grant) = workstation::on_row(&record)? else { return Ok(()) };
                messages::sync_directory(&records)?;
                let generation = controller::Owners::read(&state)?.public(&scope)?
                    .unwrap_or(Value::Null)["generation"].clone();
                grant.recheck_available(&state, &generation)?;
                ensure!(grant.task_binding(&task)? == record["workstationTask"], "workstation task was replaced");
                grant.check_claim(&state, true)
            };
            #[cfg(target_os = "linux")]
            if let Err(error) = claim() {
                let failure = workstation::Preflight {
                    category: "workstation_stale",
                    diagnostic: format!("{error:#}"),
                };
                // The reservation is already bound. Keep it across a failed
                // claim so a retry cannot replace the original task.
                record_preflight(&mut record, &failure)?;
                return Ok(workstation::initial_result(record, false));
            }
            (pending, callback)
        };
        let mut preserve_binding = false;
        #[cfg(target_os = "linux")]
        let mut _adoption_ledger = None;
        let result = (|| -> Result<()> {
            if let Some(launch) = launch {
                #[cfg(target_os = "linux")]
                messages::sync_directory(&records)?;
                if record["backend"] == "bundled" {
                    // A backend error may happen after a guardian saw the request.
                    preserve_binding = true;
                }
                #[cfg(target_os = "linux")]
                if let Some(request) = &request {
                    write_json(&intent, &json!({"request":request,"dispatch":dispatch,"attempt":attempt,"scope":scope}), None)?;
                    messages::sync_directory(&records)?;
                }
                let answer = backend::create(&state, &record, launch, token.as_deref());
                #[cfg(target_os = "linux")]
                if opencode_opening {
                    // The hook can publish during create. Serialize promotion
                    // or cleanup with the same publisher before reading it back.
                    preserve_binding = true;
                    _adoption_ledger = Some(messages::lock_for_private_publish(&state)?);
                    host::preserve_opencode_adoption(&pending, &mut record)?;
                    preserve_binding = !record["hostSession"].is_null();
                }
                #[cfg(target_os = "linux")]
                if request.is_some() {
                    let answer = match answer {
                        Ok(reply) if matches!(reply["result"].as_str(), Some("accepted" | "definitely-not-sent" | "uncertain")) => reply,
                        _ => json!({"result":"uncertain","diagnostic":"original workstation launch awaits signed evidence"}),
                    };
                    workstation::bind_create(&mut record, answer);
                    write_json(&records.join(format!("{dispatch}.json")), &record, None)?;
                    messages::sync_directory(&records)?;
                    assignment::finish_publication(&pending)?;
                    return Ok(());
                }
                let mut answer = answer?;
                let accepted = answer["result"] == "accepted";
                #[cfg(windows)]
                if accepted && record["host"] == "opencode" {
                    record["hostSession"] = record["opencodeRequest"]["id"].clone();
                }
                if accepted
                    || answer["result"] == "uncertain"
                    || answer["unstarted"]["group_cleanup"] == "unknown"
                    || answer["unstarted"].is_object()
                    || matches!(
                        answer["category"].as_str(),
                        Some("executable_missing" | "permission_denied" | "spawn_failed" | "bundled_delegation_unavailable")
                    )
                {
                    preserve_binding = true;
                    // Bind the launch receipt to the assignment that requested it.
                    answer["dispatch"] = record["dispatch"].clone();
                    answer["attempt"] = record["attempt"].clone();
                    answer["round"] = record["round"].clone();
                    if answer["result"] == "definitely-not-sent" {
                        answer["scope"] = record["scope"].clone();
                        record["worker"] = json!({"state":"not_started","exit_code":null,"signal":null});
                    }
                    if answer["ticket"].is_object() {
                        record["backendHandle"] = answer["ticket"].clone();
                    }
                    record["create"] = answer.clone();
                    let published = records.join(format!("{dispatch}.json"));
                    write_json(&published, &record, None).with_context(|| {
                        format!("could not publish launch evidence for {dispatch}; retaining its pending assignment")
                    })?;
                    assignment::finish_publication(&pending)?;
                    // A fast OpenCode run may have finished before the launch
                    // record became visible. A failed notice must not make
                    // an accepted dispatch look safe to retry.
                    #[cfg(windows)]
                    if accepted && record["host"] == "opencode" {
                        if let Err(error) = messages::publish_windows_stop(&state, &dispatch) {
                            eprintln!("wfc: {dispatch} accepted, stop check pending: {error}");
                        }
                    }
                }
                ensure!(
                    accepted,
                    "backend create {} for {dispatch}: {}",
                    answer["result"],
                    answer["diagnostic"]
                );
                return Ok(());
            }
            // Resolve an explicit relative executable before changing to the worker's cwd.
            let program = Path::new(&self.worker[0]);
            let program = if program.is_relative() && program.components().count() > 1 {
                std::path::absolute(program)?
            } else {
                program.to_owned()
            };

            #[cfg(target_os = "linux")]
            let mut command = worker_owner::command(&program)?;
            #[cfg(not(target_os = "linux"))]
            let mut command = Command::new(program);
            controller::strip_credentials(&mut command);
            if let Some(secret) = callback {
                command.env(controller::WORKER_CALLBACK, secret);
            }
            command
                .args(&self.worker[1..])
                .current_dir(&cwd)
                .env("WFC_STATE", &state)
                .env("WFC_DISPATCH", &dispatch)
                .env("WFC_ROUND", round.to_string())
                .env("WFC_ATTEMPT", &attempt)
                .env("WFC_ROLE", &role)
                .env("WFC_TASK", &task)
                .env("WFC_SCOPE", &scope)
                .env("WFC_REPORT", &report)
                .stdin(Stdio::null());
            #[cfg(target_os = "linux")]
            worker_owner::launch(command)?;
            #[cfg(not(target_os = "linux"))]
            {
                let exit = command
                    .stdout(Stdio::null())
                    .status()
                    .context("start controlled worker")?;
                ensure!(exit.success(), "worker for {dispatch} exited with {exit}");
            }
            Ok(())
        })();
        if let Err(err) = result {
            if preserve_binding {
                return Err(err);
            }
            match fs::remove_file(&pending) {
                Ok(()) => (),
                Err(e) if e.kind() == ErrorKind::NotFound => (),
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("{err:#}; removing unpublished dispatch {dispatch} also failed")
                    })
                }
            }
            return Err(err);
        }
        #[cfg(not(target_os = "linux"))]
        if self.host.is_none() {
            fs::rename(&pending, records.join(format!("{dispatch}.json"))).with_context(|| {
                format!("worker succeeded but publishing dispatch {dispatch} failed")
            })?;
        }
        #[cfg(target_os = "linux")]
        if request.is_some() {
            return Ok(workstation::initial_result(record, false));
        }
        record
            .as_object_mut()
            .unwrap()
            .remove(controller::CALLBACK_HASH);
        Ok(record)
    }
}

fn bind_worker_callback(record: &mut Value, launch: Option<&mut host::Launch>) -> String {
    let secret = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    record[controller::CALLBACK_HASH] = json!(messages::body_hash(&secret));
    if let Some(launch) = launch {
        launch
            .env
            .insert(controller::WORKER_CALLBACK.into(), json!(secret));
    }
    secret
}

// Publish a complete generation while callback readers can still use .pending.
pub(crate) fn write_json(
    path: &Path,
    value: &Value,
    permissions: Option<fs::Permissions>,
) -> Result<()> {
    let temp = path.with_extension(format!("{}.tmp", Uuid::new_v4().simple()));
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(&temp)?;
    let result = (|| -> Result<()> {
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        serde_json::to_writer(&file, value)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

// Resolve links before creating directories: even a link in the middle of the
// assigned path may point to a directory that the worker does not have yet.
fn follow_report_links(resolved: &mut PathBuf, path: &Path, remaining: &mut usize) -> Result<()> {
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            resolved.pop();
            continue;
        }
        resolved.push(component);
        if matches!(component, Component::Normal(_)) && resolved.is_symlink() {
            *remaining = remaining
                .checked_sub(1)
                .context("too many symbolic links in report path")?;
            let target = fs::read_link(&*resolved).context("read report link")?;
            resolved.pop();
            follow_report_links(resolved, &target, remaining)?;
        }
    }
    Ok(())
}

fn resolve_report_path(path: &Path) -> Result<PathBuf> {
    let mut resolved = PathBuf::new();
    let mut remaining_links = 40;
    follow_report_links(
        &mut resolved,
        &std::path::absolute(path)?,
        &mut remaining_links,
    )?;
    Ok(resolved)
}

fn report_destination(path: &Path) -> Result<PathBuf> {
    let resolved = resolve_report_path(path)?;
    match resolved.canonicalize() {
        Ok(report) => {
            ensure!(report.is_file(), "--report must name a file");
            Ok(report)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let parent = resolved.parent().context("missing report directory")?;
            let name = resolved.file_name().context("missing report filename")?;
            fs::create_dir_all(parent).context("create report directory")?;
            Ok(parent.canonicalize()?.join(name))
        }
        Err(e) => Err(e).context("resolve report destination"),
    }
}

pub(crate) fn state_dir() -> Result<PathBuf> {
    let root = match env::var_os("WFC_STATE") {
        Some(dir) => {
            ensure!(!dir.is_empty(), "empty WFC_STATE");
            PathBuf::from(dir)
        }
        None => env::home_dir()
            .context("set WFC_STATE to a state directory")?
            .join(".local/state/agent-router"),
    };
    Ok(std::path::absolute(root)?)
}

pub(crate) fn writable_state_dir() -> Result<PathBuf> {
    let state = state_dir();
    if let Ok(path) = &state {
        ensure_state_writable(path)?;
    }
    #[cfg(target_os = "linux")]
    if env::var_os("WFC_STATE").is_some_and(|value| value.is_empty()) {
        // An empty override selects the legacy default for reads.
        check_legacy_state_path(None)?;
    }
    state
}

pub(crate) fn reject_tmux_history(state: &Path, dispatch: &str) -> Result<()> {
    ensure!(
        !assignment::has_tmux_history(&state.join("dispatches"), dispatch)?,
        "{}",
        assignment::TMUX_HISTORY_ONLY
    );
    Ok(())
}

pub(crate) fn ensure_state_writable(state: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        ensure_no_legacy_db(state)?;
        check_legacy_state_path(Some(state))?;
        legacy_import::published(state)?;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = state;
    Ok(())
}

#[cfg(target_os = "linux")]
const LEGACY_WRITE_GUIDANCE: &str =
    "Stop legacy writers and import into a new isolated WFC_STATE before writing with Rust.";

#[cfg(target_os = "linux")]
fn check_legacy_state_path(native: Option<&Path>) -> Result<()> {
    match wfc_legacy_state::state_dir() {
        Ok(legacy) if Some(legacy.as_path()) != native => ensure_no_legacy_db(&legacy),
        Ok(_) => Ok(()),
        Err(error) if error.is::<wfc_legacy_state::UnknownHomeAccount>() => Ok(()),
        Err(error) => Err(error).context(format!(
            "legacy state write blocked while resolving the Python state path. {LEGACY_WRITE_GUIDANCE}"
        )),
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn ensure_no_legacy_db(state: &Path) -> Result<()> {
    // An entry or recovery sidecar is sufficient. Opening SQLite to establish
    // its type or contents can require recovery or create sidecars.
    for name in [
        "router.db",
        "router.db-wal",
        "router.db-shm",
        "router.db-journal",
    ] {
        let path = state.join(name);
        let blocked = || {
            format!(
                "legacy state write blocked at {}. {LEGACY_WRITE_GUIDANCE}",
                path.display()
            )
        };
        match fs::symlink_metadata(&path) {
            Ok(_) => anyhow::bail!("{}", blocked()),
            Err(error) if error.kind() == ErrorKind::NotFound => (),
            Err(error) => return Err(error).with_context(blocked),
        }
    }
    Ok(())
}

fn valid_id(id: &str) -> bool {
    valid_identity(id, "d-")
}

fn record_scope(record: &Value) -> Option<&str> {
    if record["scope"].is_null() {
        record["dispatch"].as_str()
    } else {
        record["scope"].as_str()
    }
}

fn valid_identity(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|hex| {
        (hex.len() == 32
            || (prefix == "d-" && hex.len() == 8)
            || (prefix == "a-" && hex.len() == 12))
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn read_record(path: &Path) -> Result<Value> {
    let file =
        File::open(path).with_context(|| format!("open dispatch record {}", path.display()))?;
    decode_record(file, path)
}

fn decode_record(file: File, path: &Path) -> Result<Value> {
    let mut record: Value = serde_json::from_reader(std::io::BufReader::new(file))
        .with_context(|| format!("read dispatch record {}", path.display()))?;
    ensure!(
        record["dispatch"]
            .as_str()
            .is_some_and(|id| path.file_stem() == Some(OsStr::new(id))),
        "dispatch record identity mismatch in {}",
        path.display()
    );
    // The original hosted records predate the explicit backend column.
    if assignment::tmux_history(&record) && (record["backend"].is_null() || record["backend"] == "")
    {
        record["backend"] = json!("tmux");
    }
    Ok(record)
}

pub fn status(id: Option<&OsStr>, active: bool) -> Result<Value> {
    #[cfg(target_os = "linux")]
    if let Some(state) = legacy_view_state(id, StateView::Status)? {
        let dispatch = id
            .map(|id| id.to_str().context("invalid dispatch ID"))
            .transpose()?;
        return wfc_legacy_state::status(&state, dispatch, active);
    }
    status_with_history(id, active, messages::history)
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum StateView {
    Status,
    ReclaimPreview,
    ReclaimConfirm,
}

#[cfg(target_os = "linux")]
fn ledger_metadata(path: &Path, view: StateView) -> Result<Option<fs::Metadata>> {
    let inspect = || format!("inspect {}", path.display());
    let metadata = if view != StateView::Status {
        fs::symlink_metadata(path)
    } else {
        fs::metadata(path)
    };
    match metadata {
        // Distinguish a missing entry from a link whose target cannot be verified.
        Ok(metadata) if metadata.file_type().is_symlink() => {
            fs::metadata(path).map(Some).with_context(inspect)
        }
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(inspect),
    }
}

#[cfg(target_os = "linux")]
fn native_ledger_exists(path: &Path, view: StateView, no_legacy: bool) -> Result<bool> {
    let Some(metadata) = ledger_metadata(path, view)? else {
        return Ok(false);
    };
    // With no legacy store, a known directory type leaves named previews on
    // the original native path (including its unknown-dispatch diagnostics).
    if metadata.is_dir() && view == StateView::ReclaimPreview && no_legacy {
        return Ok(false);
    }
    ensure!(
        metadata.is_file(),
        "{} is not a regular file",
        path.display()
    );
    if view != StateView::Status {
        // A regular file can still be unreadable to this caller.
        use std::os::unix::fs::OpenOptionsExt;
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .with_context(|| format!("open {}", path.display()))?;
        ensure!(
            file.metadata()?.is_file(),
            "{} is not a regular file",
            path.display()
        );
    }
    Ok(true)
}

#[cfg(target_os = "linux")]
fn missing_named_home(configured: Option<&OsStr>, error: &anyhow::Error) -> bool {
    let named_home = configured.is_some_and(|path| {
        Path::new(path)
            .components()
            .find(|part| *part != Component::CurDir)
            .is_some_and(|part| {
                matches!(part, Component::Normal(name)
                if name != "~" && name.as_encoded_bytes().starts_with(b"~"))
            })
    });
    named_home && !error.is::<std::io::Error>() && error.chain().nth(1).is_none()
}

#[cfg(target_os = "linux")]
fn legacy_view_state(id: Option<&OsStr>, view: StateView) -> Result<Option<PathBuf>> {
    let configured = env::var_os("WFC_STATE");
    if configured.as_ref().is_some_and(|value| value.is_empty()) {
        return Ok(Some(wfc_legacy_state::state_dir()?));
    }
    let legacy = wfc_legacy_state::state_dir().and_then(|state| {
        let database = state.join("router.db");
        Ok(database.try_exists()?.then_some(state))
    });
    let no_legacy = matches!(legacy, Ok(None));
    if no_legacy && view == StateView::Status {
        return Ok(None);
    }
    let native = state_dir()?;
    let ledger = native.join("messages.json");
    match native_ledger_exists(&ledger, view, no_legacy) {
        Ok(true) => return Ok(None),
        Ok(false) => {}
        Err(error) => {
            if view == StateView::ReclaimPreview
                && matches!(&legacy, Ok(Some(state)) if wfc_legacy_state::can_preview_router_db(state))
            {
                // The offline preview makes no native ownership claim.
                return legacy;
            }
            return Err(error);
        }
    }
    if no_legacy {
        return Ok(None);
    }
    let dispatches = native.join("dispatches");
    // Opening a known assignment only requires traversal permission. A list
    // still needs to enumerate the directory and reports permission errors.
    if let Some(id) = id.and_then(OsStr::to_str).filter(|id| valid_id(id)) {
        match assignment::open_assignment(&dispatches, id) {
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("open dispatch record {id}")),
        }
    }
    // Prefer the original Rust view when both stores have records. Their dispatch
    // and receipt IDs are independent, so one query must use a single store.
    if !assignment::ids(&dispatches)?.is_empty() || !messages::relay::waiters(&native)?.is_empty() {
        return Ok(None);
    }
    // ~account/dir is also a valid literal Rust path. A missing account is
    // reported without a system error by legacy discovery.
    match legacy {
        Err(error) if missing_named_home(configured.as_deref(), &error) => Ok(None),
        result => result,
    }
}

fn observe_dispatch(
    state: &Path,
    dir: &Path,
    record: &mut Value,
    read_only: bool,
) -> Result<Value> {
    #[cfg(not(target_os = "linux"))]
    let _ = dir;
    let tmux_history = assignment::tmux_history(record);
    #[cfg(windows)]
    if record["codexTask"].is_object() {
        managed_codex::observe(record);
    }
    if tmux_history {
        record["historyOnly"] = json!(true);
        record["tmuxAlive"] = Value::Null;
    }
    if record["createPending"] == true && record["publicationDiagnostic"].is_string() {
        record["worker"] = json!({"state":"unknown"});
        record["backendResult"] = json!("uncertain");
        record["backendAlive"] = Value::Null;
        return Ok(json!({"result":"uncertain","diagnostic":record["publicationDiagnostic"]}));
    } else if tmux_history || record["host"].is_string() {
        let (worker, inspection) = if read_only {
            backend::observe_with_mode(state, record, true)?
        } else {
            backend::observe(state, record)?
        };
        backend::copy_close_fields(&inspection, record);
        if record["backend"] == "bundled" {
            if record["create"].is_null() {
                record["createPending"] = json!(true);
            }
            record["backendHandle"] = inspection["ticket"].clone();
            record["backendObservation"] = inspection.clone();
            #[cfg(windows)]
            if inspection["closePending"] == true {
                record["closePending"] = json!(true);
            }
        }
        record["worker"] = worker;
        record["backendResult"] = inspection["result"].clone();
        if (tmux_history || record["backend"] == "herdr") && inspection["diagnostic"].is_string() {
            record["backendDiagnostic"] = inspection["diagnostic"].clone();
        }
        record["backendAlive"] = if inspection["alive"] == true && inspection["owned"] != true {
            Value::Null
        } else {
            inspection["alive"].clone()
        };
        return Ok(inspection);
    } else {
        #[cfg(target_os = "linux")]
        if record.get("worker").is_some() {
            record["worker"] = match worker_owner::status(dir, record) {
                Ok(worker) => worker,
                Err(_) if record["createPending"] == true => json!({"state":"unknown"}),
                Err(e) => return Err(e),
            };
        }
        record["backendAlive"] = match record["worker"]["state"].as_str() {
            Some("running") => json!(true),
            Some("unknown") => Value::Null,
            _ => json!(false),
        };
    }
    let alive = &record["backendAlive"];
    Ok(if alive.is_null() {
        json!({"result":"uncertain","diagnostic":"worker state is unconfirmed"})
    } else {
        json!({"result":"accepted","alive":alive,"owned":true})
    })
}

fn project_dispatch(record: &mut Value, messages: &[Value], named: bool) -> Result<()> {
    let alive = record["backendAlive"].as_bool();
    if record["createPending"] == true && !assignment::identified(record) {
        for field in ["state", "status", "lifecycle"] {
            record[field] = json!("unknown");
        }
        record["rounds"] = json!([]);
        if named {
            record["messages"] = json!(messages);
        }
    } else {
        view::project(record, messages, alive, named)?;
    }
    Ok(())
}

// The integrated message ledger supplies #7's read-only messages::history.
fn status_with_history(
    id: Option<&OsStr>,
    active: bool,
    history: impl Fn(&Path, &str) -> Result<Vec<Value>>,
) -> Result<Value> {
    let state = state_dir()?;
    let dir = state.join("dispatches");
    let mut dispatches = Vec::new();
    let mut orphan_history = None;
    if let Some(id) = id {
        let id = id
            .to_str()
            .filter(|s| valid_id(s))
            .context("invalid dispatch ID")?;
        let row = match assignment::public_record(&dir, id)? {
            Some(row) => row,
            None => {
                let messages = history(&state, id)?;
                let last = messages
                    .last()
                    .with_context(|| format!("unknown dispatch {id}"))?;
                let row = json!({"dispatch":id,"round":last["round"],"attempt":last["attempt"],"scope":last["scope"],"role":last["role"],"report":last["report"]});
                orphan_history = Some(messages);
                row
            }
        };
        dispatches.push(row);
    } else {
        for id in assignment::ids(&dir)? {
            if let Some(row) = assignment::public_record(&dir, &id)? {
                dispatches.push(row);
            }
        }
    }
    let mut undelivered = Vec::new();
    let mut reclaimable = Vec::new();
    let owners = controller::Owners::read(&state)?;
    #[cfg(target_os = "linux")]
    let read_only = ensure_state_writable(&state).is_err();
    #[cfg(not(target_os = "linux"))]
    let read_only = false;
    for record in &mut dispatches {
        #[cfg(target_os = "linux")]
        let runtime_row =
            (record["backend"] == "bundled" && record["host"] == "codex").then(|| record.clone());
        observe_dispatch(&state, &dir, record, read_only)?;
        record
            .as_object_mut()
            .unwrap()
            .remove(controller::CALLBACK_HASH);
        record
            .as_object_mut()
            .unwrap()
            .remove(controller::CALLBACK_REF_HASH);
        #[cfg(target_os = "linux")]
        for field in [handoff::PENDING_CALLBACK_HASH, input::NO_SEND_RECOVERY] {
            record.as_object_mut().unwrap().remove(field);
        }
        if let Some(scope) = record_scope(record) {
            if let Some(owner) = owners.public(scope)? {
                record["controllerOwner"] = owner;
            }
        }
        // Read completion messages after observing the worker. A worker can
        // publish done and exit while its backend is being queried.
        let messages = match orphan_history.take() {
            Some(messages) => messages,
            None => history(
                &state,
                record["dispatch"].as_str().context("missing dispatch")?,
            )?,
        };
        let messages = view::merged_history(record, messages)?;
        // Active unknown receipts remain visible for operator resolution.
        let boundary = messages::message_boundary(
            &dir,
            record["dispatch"].as_str().context("missing dispatch")?,
        );
        undelivered.extend(
            messages
                .iter()
                .filter(|m| {
                    m["legacyArchiveOnly"] != true
                        && m["legacyDeliveryHeld"] != true
                        && m["withdrawn"] != true
                        && m["to"] == "controller"
                        && (m["state"] == "unsent" || m["state"] == "unknown")
                        && boundary
                            .refusal(m["round"].as_u64(), m["attempt"].as_str())
                            .is_none()
                })
                .cloned(),
        );
        #[cfg(target_os = "linux")]
        if let Some(observation) = runtime_row.and_then(|before| {
            let dispatch = before["dispatch"].as_str()?;
            let current = assignment::public_record(&dir, dispatch).ok()??;
            if current != before {
                return None;
            }
            let sample = runtime_fault::Observation::read(
                &state,
                &current,
                runtime_fault::ReadMode::Status,
            )?;
            sample.status(runtime_fault::last_accepted_input(record, &messages))
        }) {
            record["runtimeObservation"] = observation;
        }
        project_dispatch(record, &messages, id.is_some())?;
    }
    if active {
        dispatches.retain(|row| {
            if row["state"] != "done"
                || row["closePending"] == true
                || (row["backend"] == "bundled"
                    && (row["createPending"] == true || row["backendAlive"].is_null()))
                || row["resourceCleanup"] == "uncertain"
                || assignment::unresolved_resume(row).is_some()
                || assignment::unresolved_handoff(row).is_some()
            {
                return true;
            }
            if row["backendAlive"] == true && row["reclaimed"].is_null() {
                reclaimable.push(
                    json!({"dispatch":row["dispatch"],"label":row["label"],"tmux":row["tmux"]}),
                );
            }
            false
        });
    }
    undelivered.sort_by_key(|v| v["id"].as_u64());
    let mut response =
        json!({"state":state,"dispatches":dispatches,"undelivered":undelivered,"waiters":[]});
    #[cfg(any(target_os = "linux", windows))]
    {
        response["waiters"] = json!(messages::relay::waiters(&state)?);
    }
    if active {
        response["reclaimable"] = json!(reclaimable);
    }
    Ok(response)
}
