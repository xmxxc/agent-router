use super::*;
use crate::bundled::{self, ResumeFixture};

struct Fixture {
    root: PathBuf,
    state: PathBuf,
    allocation: PathBuf,
    codex: PathBuf,
}

impl Fixture {
    fn new() -> Result<Self> {
        let root = std::env::temp_dir().join(format!("wfc-r6-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root)?;
        let root = root.canonicalize()?;
        let fixture = Self {
            state: root.join("state"),
            allocation: root.join("allocations"),
            codex: root.join("tool"),
            root,
        };
        fs::create_dir_all(fixture.state.join("dispatches"))?;
        fs::create_dir(fixture.state.join("workstations"))?;
        fs::create_dir(&fixture.allocation)?;
        fs::write(&fixture.codex, b"fixture tool")?;
        Ok(fixture)
    }

    fn grant(&self, name: &str, dispatch: &str) -> Result<Grant> {
        let path = self.allocation.join(name);
        fs::create_dir(&path)?;
        let seat = Seat {
            id: name.into(),
            scope: "fixture".into(),
            role: "worker".into(),
            access: Access::Implement,
            cwd: path.join("work"),
            tasks: path.join("tasks"),
            reports: path.join("reports"),
            runtime: path.join("runtime"),
            codex: self.codex.clone(),
            git_read: None,
            candidate_sha256: None,
            expires_at: u64::MAX,
        };
        for directory in seat.paths() {
            fs::create_dir(directory)?;
        }
        Ok(Grant {
            policy: self.allocation.join(".wfc-policy.json"),
            controller_state: self.state.clone(),
            allocation_root: self.allocation.clone(),
            authority: [
                paths::identity(&directory(&self.state)?),
                paths::identity(&directory(&self.allocation)?),
            ],
            executable: paths::stamp(&fs::metadata(&self.codex)?),
            git_identity: None,
            git_marker: None,
            dispatch: dispatch.into(),
            owner_generation: json!(1),
            directories: identities(&seat)?,
            seat,
        })
    }

    fn assignment(&self, grant: &Grant) -> PathBuf {
        self.state
            .join("dispatches")
            .join(format!("{}.json", grant.dispatch))
    }

    fn ticket(
        &self,
        grant: &Grant,
        attempt: &str,
        phase: ResumeFixture,
    ) -> Result<(Value, PathBuf)> {
        let (ticket, cleanup, _) = bundled::resume_ticket_fixture_with_workstation(
            &self.state,
            &grant.dispatch,
            attempt,
            phase,
            true,
            true,
        )?;
        Ok((ticket, cleanup))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

const DISPATCH: &str = "d-11111111111111111111111111111111";
const FIRST: &str = "a-22222222222222222222222222222222";
const NEXT: &str = "a-33333333333333333333333333333333";
const REQUEST: &str = "1111111111111111111111111111111122222222222222222222222222222222";

#[test]
fn reused_inode_of_missing_checkout_requires_exact_old_cleanup() -> Result<()> {
    let mut temp = Fixture::new()?;
    let mut old = temp.grant("old", DISPATCH)?;
    fs::remove_dir(&old.seat.cwd)?;
    let new = temp.grant("new", "d-44444444444444444444444444444444")?;
    // Model the inode reuse independently of a particular allocator's
    // directory allocation order.
    old.directories[0] = new.directories[0];
    let (ticket, cleanup) = temp.ticket(&old, FIRST, ResumeFixture::Closed)?;
    let row = json!({"dispatch":DISPATCH,"scope":"fixture","role":"worker",
        "cwd":old.cwd(),"report":old.reports().join("report"),"workstation":old,
        "attempt":FIRST,"round":1,"create":{"result":"accepted","ticket":ticket},
        "backendHandle":ticket,"audit":[{"operation":"close","attempt":FIRST}]});
    super::super::write_json(&temp.assignment(&old), &row, None)?;
    let claim = old.claim_path(&temp.state);
    super::super::write_json(&claim, &json!(old), None)?;

    let mounts = mounts::Snapshot::read()?;
    let roots = new.mount_roots(&mounts)?;
    let tools = [(paths::absolute(&temp.codex)?, temp.codex.clone())];
    let check = || new.check_claims(&temp.state, &mounts, &roots, &tools);
    let evidence = fs::read(&cleanup)?;
    fs::remove_file(&cleanup)?;
    assert!(check()
        .unwrap_err()
        .to_string()
        .contains("verified execution cleanup"));
    fs::write(&cleanup, evidence)?;
    check()?;
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(temp.assignment(&old))?)?,
        row
    );
    assert_eq!(read_claim_record::<Grant>(&claim)?, old);

    // An extant root with a changed identity is never treated as a removed one.
    fs::create_dir(&old.seat.cwd)?;
    assert!(check().is_err());

    fs::remove_dir_all(&old.allocation_root)?;
    temp.allocation = temp.root.join("other-allocations");
    fs::create_dir(&temp.allocation)?;
    let other = temp.grant("other", "d-55555555555555555555555555555555")?;
    let roots = other.mount_roots(&mounts)?;
    let check = || other.check_claims(&temp.state, &mounts, &roots, &tools);
    let evidence = fs::read(&cleanup)?;
    fs::remove_file(&cleanup)?;
    assert!(check().is_err());
    fs::write(&cleanup, evidence)?;
    check()?;
    Ok(())
}

#[test]
fn replacement_settlement_requires_the_signed_unstarted_generation() -> Result<()> {
    for phase in [ResumeFixture::StartupFault, ResumeFixture::IndexFault] {
        check_replacement_settlement(phase)?;
    }
    Ok(())
}

fn check_replacement_settlement(phase: ResumeFixture) -> Result<()> {
    let temp = Fixture::new()?;
    let grant = temp.grant("seat", DISPATCH)?;
    let (prior, _) = temp.ticket(&grant, FIRST, ResumeFixture::Closed)?;
    let proof = bundled::inspect_resume_cleanup(&temp.state, &prior)?;
    bundled::apply_resume_cleanup(&temp.state, &prior, &proof)?;
    let row = json!({"dispatch":DISPATCH,"round":1,"attempt":NEXT,"executionId":NEXT,
        "cwd":grant.cwd(),"report":grant.reports().join("report"),"scope":"fixture","role":"worker",
        "backend":"bundled","host":"codex","bundledStartupCommit":true,
        "workstation":grant,"workstationRequest":REQUEST,
        "create":{"result":"uncertain"},"workstationInitial":{"attempt":FIRST},
        "rounds":[{"attempt":FIRST},{"attempt":NEXT,"state":"unknown"}],
        "audit":[{"id":1,"dispatch":DISPATCH,"operation":"resume","round":1,
            "attempt":NEXT,"fromAttempt":FIRST,"toAttempt":NEXT,"result":"uncertain",
            "priorBackendHandle":prior,"priorCreate":{"ticket":prior,"result":"accepted"}}]});
    let path = temp.assignment(&grant);
    super::super::write_json(&path, &row, None)?;
    let recover = |row: &Value| {
        super::super::resume::recover_unstarted_workstation_resume(&temp.state, row, || Ok(()))
    };
    assert!(recover(&row)?.is_none());
    let (replacement, cleanup) = temp.ticket(&grant, NEXT, phase)?;
    let evidence = fs::read(&cleanup)?;
    fs::remove_file(&cleanup)?;
    assert!(recover(&row)?.is_none());
    fs::write(&cleanup, evidence)?;

    let mut conflicting = row.clone();
    conflicting["create"]["ticket"] = prior.clone();
    assert!(recover(&conflicting)?.is_none());
    let settled = recover(&row)?.context("missing settled resume")?;
    assert_eq!(settled["create"]["ticket"], replacement);
    assert_eq!(settled["backendHandle"], replacement);
    assert_eq!(settled["worker"]["state"], "not_started");
    assert_eq!(settled["audit"][0]["result"], "definitely-not-sent");
    assert_eq!(
        settled["audit"][0]["priorCreate"],
        row["audit"][0]["priorCreate"]
    );
    assert_eq!(settled["workstationInitial"], row["workstationInitial"]);
    super::super::worker_owner::require_resolved_resume(&settled)?;
    assert!(bundled::workstation_unstarted_and_clean(
        &temp.state,
        &replacement
    )?);
    assert!(recover(&settled)?.is_none());
    let mut status = settled;
    super::super::observe_dispatch(
        &temp.state, &temp.state.join("dispatches"), &mut status, true,
    )?;
    assert_eq!(status["worker"]["state"], "not_started");
    assert_eq!(status["backendObservation"]["result"], "definitely-not-sent");

    Ok(())
}

pub(in crate::workflow) fn with_reply_grant(
    run: impl FnOnce(&Path, &Value, &str, bool) -> Result<()>,
) -> Result<()> {
    let temp = Fixture::new()?;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&temp.codex, fs::Permissions::from_mode(0o700))?;
    let grant = temp.grant("seat", DISPATCH)?;
    super::super::write_json(&grant.policy, &json!({
        "controllerState":temp.state,"allocationRoot":temp.allocation,"seats":[grant.seat],
    }), None)?;
    grant.check_domain(true)?;
    grant.check_claim(&temp.state, true)?;
    let token = "synthetic-reply-owner";
    super::super::write_json(&temp.state.join("controller-owners.json"), &json!({
        "fixture":{"owner":"fixture","generation":1,
            "until":chrono::Utc::now().timestamp() as f64 + 300.0,
            "fingerprint":super::super::messages::body_hash(token),"retired":[]},
    }), None)?;
    let task = grant.tasks().join("task");
    fs::write(&task, b"synthetic task")?;
    fs::set_permissions(&task, fs::Permissions::from_mode(0o600))?;
    let row = json!({"dispatch":DISPATCH,"role":"worker","scope":"fixture",
        "cwd":grant.cwd(),"report":grant.reports().join("report"),"task":task,
        "workstation":grant,"workstationTask":grant.task_binding(&task)?});
    let launch_supported = grant.checked_tools(&mounts::Snapshot::read()?).is_ok();
    run(&temp.state, &row, token, launch_supported)
}
