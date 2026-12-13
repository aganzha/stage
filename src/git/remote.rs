// SPDX-FileCopyrightText: 2024 Aleksey Ganzha <aganzha@yandex.ru>
//
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::git::{branch::BranchData, get_upstream, merge, DeferRefresh};
use anyhow::{anyhow, Result};
use async_channel::Sender;
use git2;
use log::{debug, trace};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex};

const PLAIN_PASSWORD: &str = "plain text password required";

#[derive(Debug, Default)]
pub struct RemoteResponse {
    pub body: Option<Vec<String>>,
    pub error: Option<String>,
}

impl fmt::Display for RemoteResponse {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:?} {:?}", self.error, self.body)
    }
}
impl From<git2::Error> for RemoteResponse {
    fn from(err: git2::Error) -> RemoteResponse {
        RemoteResponse {
            body: Some(vec![err.message().to_string()]),
            error: Some(format!(
                "Git2 error class {:?} code {:?}",
                err.class(),
                err.code()
            )),
        }
    }
}

impl From<String> for RemoteResponse {
    fn from(message: String) -> RemoteResponse {
        RemoteResponse {
            body: None,
            error: Some(message),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Authorizer {
    login_pass: Option<crate::LoginPassword>,
}

impl Authorizer {
    pub fn new(login_pass: crate::LoginPassword) -> Self {
        Self {
            login_pass: Some(login_pass),
        }
    }

    pub fn callbacks(&self) -> git2::RemoteCallbacks<'_> {
        let mut callbacks = git2::RemoteCallbacks::new();
        callbacks.credentials({
            move |_url, username_from_url, allowed_types| {
                if allowed_types.contains(git2::CredentialType::SSH_KEY) {
                    return git2::Cred::ssh_key_from_agent(username_from_url.unwrap());
                }
                if allowed_types == git2::CredentialType::USER_PASS_PLAINTEXT {
                    let login_pass = self.login_pass.clone().unwrap();
                    return git2::Cred::userpass_plaintext(&login_pass.login, &login_pass.password);
                }
                todo!("implement other types");
            }
        });
        callbacks
    }
}

pub fn make_authorized_remote<'a>(
    repo: &'a git2::Repository,
    remote_name: &'a str,
    direction: git2::Direction,
    received_from_user: Authorizer,
    sender: Sender<crate::Event>,
) -> Result<(git2::Remote<'a>, Authorizer), RemoteResponse> {
    let mut callbacks = git2::RemoteCallbacks::new();

    let stored: Rc<RefCell<Authorizer>> = Rc::new(RefCell::new(received_from_user.clone()));

    callbacks.credentials({
        let sender = sender.clone();
        let stored = stored.clone();
        move |_url, username_from_url, allowed_types| {
            if allowed_types.contains(git2::CredentialType::SSH_KEY) {
                let result = git2::Cred::ssh_key_from_agent(username_from_url.unwrap());
                return result;
            }
            if allowed_types == git2::CredentialType::USER_PASS_PLAINTEXT {
                if let Some(login_pass) = &received_from_user.login_pass {
                    let plain_result =
                        git2::Cred::userpass_plaintext(&login_pass.login, &login_pass.password);
                    return plain_result;
                } else {
                    let auth_request =
                        Arc::new((Mutex::new(crate::LoginPassword::default()), Condvar::new()));
                    let ui_auth_request = auth_request.clone();
                    sender
                        .send_blocking(crate::Event::UserInputRequired(ui_auth_request))
                        .expect("cant send through channel");

                    let mut login_pass = auth_request.0.lock().unwrap();

                    while login_pass.pending {
                        login_pass = auth_request.1.wait(login_pass).unwrap();
                    }

                    if login_pass.cancel {
                        return Err(git2::Error::from_str(PLAIN_PASSWORD));
                    }
                    stored.replace(Authorizer::new(login_pass.clone()));
                    let plain_result =
                        git2::Cred::userpass_plaintext(&login_pass.login, &login_pass.password);
                    return plain_result;
                }
            }
            todo!("implement other types");
        }
    });

    let mut remote = repo.find_remote(remote_name).unwrap();
    if let Err(error) = remote.connect_auth(direction, Some(callbacks), None) {
        if error.message() != PLAIN_PASSWORD {
            // "unknown ssl error" and valid login_pass was already provided
            // by user. looks like it happens when some time pass while user
            // enters credentials. THis error does not occur if provide credentials
            // immidiatelly, so thats annother attempt to authorize with same
            // credentials
            if stored.borrow().login_pass.is_some() {
                return make_authorized_remote(
                    repo,
                    remote_name,
                    direction,
                    stored.borrow().clone(),
                    sender,
                );
            }
        }
        return Err(error.into());
    }
    let authorizer = (*stored.borrow()).clone();
    Ok((remote, authorizer))
}

pub fn set_remote_callbacks(callbacks: &mut git2::RemoteCallbacks) -> Rc<RefCell<RemoteResponse>> {
    callbacks.push_transfer_progress(|s1, s2, s3| {
        debug!("push_transfer_progress {:?} {:?} {:?}", s1, s2, s3);
    });

    let mut progress_counts: HashMap<usize, usize> = HashMap::new();
    callbacks.transfer_progress(move |progress| {
        let bytes = progress.received_bytes();
        if let Some(cnt) = progress_counts.get(&bytes) {
            progress_counts.insert(bytes, cnt + 1);
        } else {
            progress_counts.insert(bytes, 1);
        }
        // progress_counts[] = 1;
        trace!("transfer progress {:?}", bytes);
        true
    });

    callbacks.pack_progress(|stage, s1, s2| {
        debug!("pack progress {:?} {:?} {:?}", stage, s1, s2);
    });

    let response = Rc::new(RefCell::new(RemoteResponse::default()));

    callbacks.sideband_progress({
        let r = response.clone();
        move |response| {
            let str_resp = String::from_utf8_lossy(response).into_owned();
            debug!("push.sideband progress {:?}", str_resp);
            let mut rr = r.borrow_mut();
            if let Some(body) = &mut rr.body {
                body.push(str_resp);
            } else {
                rr.body.replace(vec![str_resp]);
            }
            true
        }
    });

    callbacks.push_update_reference({
        let r = response.clone();
        move |ref_name, opt_status| {
            trace!("push update ref {:?}", ref_name);
            trace!("push status {:?}", opt_status);
            if let Some(status) = opt_status {
                let mut rr = r.borrow_mut();
                rr.error.replace(String::from(status));
                return Err(git2::Error::from_str(status));
            }
            Ok(())
        }
    });

    callbacks.certificate_check(|_cert, error| {
        debug!("certificate_check. error? {:?}", error);
        Ok(git2::CertificateCheckStatus::CertificateOk)
    });

    callbacks.push_negotiation(|update| {
        if !update.is_empty() {
            debug!(
                "push_negotiation {:?} {:?}",
                update[0].src_refname(),
                update[0].dst_refname()
            );
        }
        Ok(())
    });
    response
}

pub fn update_remote(path: PathBuf, sender: Sender<crate::Event>) -> Result<(), git2::Error> {
    let _updater = DeferRefresh::new(path.clone(), sender.clone(), true, true);
    let repo = git2::Repository::open(path)?;
    let mut errors: HashMap<&str, Vec<anyhow::Error>> = HashMap::new();

    let remotes = repo.remotes()?;
    for remote_name in &remotes {
        let remote_name = remote_name.unwrap();
        let sender = sender.clone();
        match make_authorized_remote(
            &repo,
            remote_name,
            git2::Direction::Fetch,
            Authorizer::default(),
            sender.clone(),
        ) {
            Ok((mut remote, authorizer)) => {
                let mut callbacks = authorizer.callbacks();
                set_remote_callbacks(&mut callbacks);
                if let Err(err) = remote.prune(Some(callbacks)) {
                    errors.entry(remote_name).or_default().push(err.into());
                    continue;
                }
                let mut opts = git2::FetchOptions::new();
                let mut callbacks = authorizer.callbacks();
                set_remote_callbacks(&mut callbacks);
                opts.remote_callbacks(callbacks);
                let refs: [String; 0] = [];
                if let Err(err) = remote.fetch(&refs, Some(&mut opts), None) {
                    errors.entry(remote_name).or_default().push(err.into());
                    continue;
                }
            }
            Err(err) => {
                errors
                    .entry(remote_name)
                    .or_default()
                    .push(anyhow!(err.to_string()));
                continue;
            }
        }
    }
    if !errors.is_empty() {
        let mut message = String::new();
        for (k, v) in &errors {
            message.push_str(&format!("Errors for remote {:}\n", k));
            for err in v {
                message.push_str(&format!("{}\n", err));
            }
            message.push('\n');
        }
        return Err(git2::Error::from_str(&message));
    }
    Ok(())
}

#[derive(Debug)]
pub enum ShallowPushError {
    // shallow trick could not even be prepared.
    // caller should fall back to the classic direct push
    Setup(git2::Error),
    // push itself failed (authorization, hooks, non fast forward)
    Push(RemoteResponse),
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        debug!("removing shallow clone dir {:?}", self.0);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// shallow push only pays off on huge repos: on a small one the direct
// push is faster than any clone round trip. size-pack is reported by
// count-objects in KiB.
const SHALLOW_PUSH_MIN_PACK_KIB: u64 = 512 * 1024;

fn repo_is_large(path: &Path) -> bool {
    let output = match Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["count-objects", "-v"])
        .output()
    {
        Ok(output) if output.status.success() => output,
        _ => return false,
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        if let Some(value) = line.strip_prefix("size-pack: ") {
            match value.trim().parse::<u64>() {
                Ok(kib) => {
                    debug!("count-objects size-pack {} KiB", kib);
                    return kib >= SHALLOW_PUSH_MIN_PACK_KIB;
                }
                Err(err) => {
                    debug!("cant parse size-pack {:?}: {}", value, err);
                    return false;
                }
            }
        }
    }
    debug!("count-objects has no size-pack line");
    false
}

// The shallow clone must contain every local-only commit (the ones the
// remote does not have yet) and stop right at the first commit that is
// already a part of the remote history - that is the shallow boundary.
// Depth is counted in commits from the branch tip.
const MAX_SHALLOW_DEPTH: usize = 1000;

fn shallow_depth(repo: &git2::Repository, remote_name: &str) -> Option<usize> {
    let mut remote_walk = repo.revwalk().ok()?;
    remote_walk
        .push_glob(&format!("refs/remotes/{}/*", remote_name))
        .ok()?;
    let remote_oids: HashSet<git2::Oid> = remote_walk.filter_map(|oid| oid.ok()).collect();
    if remote_oids.is_empty() {
        debug!("no remote tracking refs for {:?}", remote_name);
        return None;
    }
    let mut head_walk = repo.revwalk().ok()?;
    head_walk.push_head().ok()?;
    head_walk.set_sorting(git2::Sort::TIME).ok()?;
    let mut depth: usize = 0;
    for oid in head_walk {
        let oid = oid.ok()?;
        depth += 1;
        if remote_oids.contains(&oid) {
            debug!("shallow push base {} at depth {}", oid, depth);
            return Some(depth);
        }
        if depth >= MAX_SHALLOW_DEPTH {
            debug!("no remote base commit within {} commits", MAX_SHALLOW_DEPTH);
            return None;
        }
    }
    debug!("branch history has no remote base commit at all");
    None
}

// Push takes enormous amount of time on huge repos: libgit2 opens the
// boundary commit's root tree and recursively inflates every tree object
// beneath it for every commit between tip and merge base to build the
// pack. In a monorepo with many packs (often through alternates) that is
// megabytes of tree entries and minutes of work.
//
// Trick: make a shallow clone of this very local repo into a temp dir
// (fast, local transport over file://), cut at the first commit the
// remote already has, then push from that shallow clone to the real
// remote. The remote already has everything below the shallow boundary,
// so the shallow snapshot contains exactly the objects the remote is
// missing. Only done for large repos. Requires git server side >= 1.9.
// libgit2 handles shallow repos during push:
// https://github.com/libgit2/libgit2/issues/6973
fn shallow_push(
    path: PathBuf,
    remote_name: String,
    remote_ref: String,
    tracking_remote: bool,
    sender: Sender<crate::Event>,
) -> std::result::Result<(), ShallowPushError> {
    let repo = git2::Repository::open(path.clone()).map_err(ShallowPushError::Setup)?;

    let head_ref = repo.head().map_err(ShallowPushError::Setup)?;
    if !head_ref.is_branch() {
        return Err(ShallowPushError::Setup(git2::Error::from_str(
            "head ref is not a branch",
        )));
    }
    let head_ref_name = head_ref
        .name()
        .ok_or_else(|| ShallowPushError::Setup(git2::Error::from_str("head ref has no name")))?
        .to_string();
    let branch_short = head_ref
        .shorthand()
        .ok_or_else(|| ShallowPushError::Setup(git2::Error::from_str("head ref has no shorthand")))?
        .to_string();
    let head_oid = head_ref.target().ok_or_else(|| {
        ShallowPushError::Setup(git2::Error::from_str(
            "head ref does not point to an object",
        ))
    })?;

    let refspec = format!("{}:refs/heads/{}", head_ref_name, remote_ref);
    trace!("shallow_push. refspec {}", refspec);

    let remote_url = {
        let remote = repo
            .find_remote(&remote_name)
            .map_err(ShallowPushError::Setup)?;
        remote.url().map(|u| u.to_string()).ok_or_else(|| {
            ShallowPushError::Setup(git2::Error::from_str("remote has no url configured"))
        })?
    };

    let workdir = repo
        .workdir()
        .ok_or_else(|| ShallowPushError::Setup(git2::Error::from_str("repo has no workdir")))?
        .canonicalize()
        .map_err(|err| ShallowPushError::Setup(git2::Error::from_str(&err.to_string())))?;

    if !repo_is_large(&path) {
        return Err(ShallowPushError::Setup(git2::Error::from_str(
            "repo is small enough for the direct push",
        )));
    }
    let depth = shallow_depth(&repo, &remote_name).ok_or_else(|| {
        ShallowPushError::Setup(git2::Error::from_str(
            "could not find a base commit that the remote already has",
        ))
    })?;
    debug!("shallow push depth {}", depth);
    let depth_str = depth.to_string();

    let tmp = std::env::temp_dir().join(format!(
        "stage-shallow-push-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    let _guard = TempDirGuard(tmp.clone());

    // file:// is essential: a clone from a plain local path ignores the
    // depth setting (it just hardlinks/copies the odb).
    // And it can not be done with libgit2 either: its local transport
    // has no shallow fetch support ("shallow fetch is not supported by
    // the local transport"). So the clone step is done with git cli -
    // it is purely local, no network and no credentials involved.
    // The push below is still done with libgit2 over ssh from the
    // shallow clone.
    let clone_url = format!("file://{}", workdir.display());
    let tmp_str = tmp
        .to_str()
        .ok_or_else(|| ShallowPushError::Setup(git2::Error::from_str("temp path is not utf8")))?
        .to_string();
    let clone_output = match Command::new("git")
        .args([
            "clone",
            "--depth",
            &depth_str,
            "--single-branch",
            "--no-checkout",
            "-b",
            &branch_short,
            &clone_url,
            &tmp_str,
        ])
        .output()
    {
        Ok(output) => output,
        Err(err) => {
            return Err(ShallowPushError::Setup(git2::Error::from_str(&format!(
                "cant spawn git for shallow clone: {}",
                err
            ))))
        }
    };
    if !clone_output.status.success() {
        debug!(
            "shallow clone failed: {}",
            String::from_utf8_lossy(&clone_output.stderr)
        );
        return Err(ShallowPushError::Setup(git2::Error::from_str(
            "git clone for shallow push failed",
        )));
    }
    trace!(
        "shallow clone output: {}",
        String::from_utf8_lossy(&clone_output.stderr)
    );
    debug!("shallow clone created at {:?}", tmp);

    let clone = git2::Repository::open(&tmp).map_err(ShallowPushError::Setup)?;

    clone
        .remote_set_url("origin", &remote_url)
        .map_err(ShallowPushError::Setup)?;

    let (mut remote, authorizer) = make_authorized_remote(
        &clone,
        "origin",
        git2::Direction::Push,
        Authorizer::default(),
        sender.clone(),
    )
    .map_err(ShallowPushError::Push)?;

    let mut opts = git2::PushOptions::new();
    let mut callbacks = authorizer.callbacks();

    callbacks.update_tips(|updated_ref, oid1, oid2| {
        debug!(
            "updated local references {:?} {:?} {:?}",
            updated_ref, oid1, oid2
        );
        true
    });

    let response = set_remote_callbacks(&mut callbacks);
    opts.remote_callbacks(callbacks);
    opts.packbuilder_parallelism(8);

    let result = remote.push(&[refspec.as_str()], Some(&mut opts));
    let mut rr = response.borrow_mut();

    match &result {
        Ok(_) => {}
        Err(error) => {
            if rr.error.is_none() {
                rr.error.replace(error.message().to_string());
            }
        }
    }
    if let Some(error) = &rr.error {
        let mut response_result = RemoteResponse::default();
        response_result.error.replace(error.clone());
        if let Some(body) = &rr.body {
            response_result.body.replace(body.clone());
        }
        return Err(ShallowPushError::Push(response_result));
    }

    // The push went through the shallow clone, so its remote tracking
    // ref was created there, not in the original repo (that is why
    // update_tips above must not try to set the upstream - it would
    // fail on the missing remote tracking ref). Replicate the direct
    // push side effects here, on the original repo.
    let tracking_ref = format!("refs/remotes/{}/{}", remote_name, remote_ref);
    match repo.reference(&tracking_ref, head_oid, true, "push (shallow)") {
        Ok(_) => {}
        Err(err) => debug!("cant create remote tracking ref: {:?}", err),
    }
    if tracking_remote {
        match repo
            .find_branch(&branch_short, git2::BranchType::Local)
            .and_then(|mut branch| {
                branch.set_upstream(Some(&format!("{}/{}", remote_name, remote_ref)))
            }) {
            Ok(_) => {}
            Err(err) => debug!("cant set upstream: {:?}", err),
        }
    }
    sender
        .send_blocking(crate::Event::Toast((tracking_ref, true)))
        .expect("cant send through channel");
    match get_upstream(path.clone()) {
        Ok(head) => {
            sender
                .send_blocking(crate::Event::Upstream(Some(head)))
                .expect("Could not send through channel");
        }
        Err(err) => {
            debug!("cant get Upstream {:?}", err);
            sender
                .send_blocking(crate::Event::Upstream(None))
                .expect("Could not send through channel");
        }
    }
    Ok(())
}

pub fn push(
    path: PathBuf,
    remote_name: String,
    remote_ref: String,
    tracking_remote: bool,
    is_tag: bool,
    sender: Sender<crate::Event>,
) -> Result<(), RemoteResponse> {
    let repo = git2::Repository::open(path.clone())?;

    let head_ref = repo.head()?;
    assert!(head_ref.is_branch());
    let head_ref_name = head_ref.name().ok_or("head ref has no name".to_string())?;

    let mut refspec = format!("{}:refs/heads/{}", head_ref_name, remote_ref);
    if is_tag {
        refspec = format!("refs/tags/{}:refs/tags/{}", remote_ref, remote_ref);
    }

    trace!("push. refspec {}", refspec);
    let mut branch = git2::Branch::wrap(head_ref);

    // tags have no deep history beneath them - direct push is fine there.
    // everything else: try fast shallow clone trick first
    if !is_tag {
        match shallow_push(
            path.clone(),
            remote_name.clone(),
            remote_ref.clone(),
            tracking_remote,
            sender.clone(),
        ) {
            Ok(()) => return Ok(()),
            Err(ShallowPushError::Push(rr)) => return Err(rr),
            Err(ShallowPushError::Setup(err)) => {
                debug!(
                    "shallow push setup failed ({}), falling back to direct push",
                    err
                );
            }
        }
    }

    let (mut remote, authorizer) = make_authorized_remote(
        &repo,
        &remote_name,
        git2::Direction::Push,
        Authorizer::default(),
        sender.clone(),
    )?;

    let mut opts = git2::PushOptions::new();

    let mut callbacks = authorizer.callbacks();

    callbacks.update_tips({
        let remote_ref = remote_ref.clone();
        let sender = sender.clone();
        let remote_name = remote_name.clone();
        move |updated_ref, oid1, oid2| {
            debug!(
                "updated local references {:?} {:?} {:?}",
                updated_ref, oid1, oid2
            );
            if tracking_remote {
                let refspec = format!("{}/{}", remote_name, &remote_ref);
                branch
                    .set_upstream(Some(&refspec))
                    .expect("cant set upstream");
            }
            sender
                .send_blocking(crate::Event::Toast((String::from(updated_ref), true)))
                .expect("cant send through channel");
            match get_upstream(path.clone()) {
                Ok(head) => {
                    sender
                        .send_blocking(crate::Event::Upstream(Some(head)))
                        .expect("Could not send through channel");
                }
                Err(err) => {
                    debug!("cant get Upstream {:?}", err);
                    sender
                        .send_blocking(crate::Event::Upstream(None))
                        .expect("Could not send through channel");
                }
            }
            // todo what is this?
            true
        }
    });

    let response = set_remote_callbacks(&mut callbacks);
    opts.remote_callbacks(callbacks);
    opts.packbuilder_parallelism(8);

    let result = remote.push(&[refspec], Some(&mut opts));
    let mut rr = response.borrow_mut();

    // there are possibly 2 errors
    // 1. - in result, when error happened before event response
    // 2. - error during response

    match &result {
        Ok(_) => {}
        Err(error) => {
            // error in rr - this is error from hooks.
            // it is more important
            if rr.error.is_none() {
                // push result is not ok
                rr.error.replace(error.message().to_string());
            }
        }
    }
    if let Some(error) = &rr.error {
        let mut response_result = RemoteResponse::default();
        response_result.error.replace(error.clone());
        if let Some(body) = &rr.body {
            // error containing response body
            response_result.body.replace(body.clone());
        }
        return Err(response_result);
    }
    Ok(())
}

pub fn pull(path: PathBuf, sender: Sender<crate::Event>) -> Result<(), RemoteResponse> {
    let defer = DeferRefresh::new(path.clone(), sender.clone(), true, true);
    let repo = git2::Repository::open(path.clone())?;

    let head_ref = repo.head()?;
    let branch = git2::Branch::wrap(head_ref);
    let err = "No remote to pull from";
    let branch_data = BranchData::from_branch(&branch, git2::BranchType::Local)?
        .ok_or(git2::Error::from_str(err))?;

    let remote_name = branch_data
        .remote_name
        .clone()
        .ok_or(git2::Error::from_str(err))?;

    // let mut remote = repo.find_remote(&remote_name)?;
    let (mut remote, authorizer) = make_authorized_remote(
        &repo,
        &remote_name,
        git2::Direction::Fetch,
        Authorizer::default(),
        sender.clone(),
    )?;

    let mut opts = git2::FetchOptions::new();
    let mut callbacks = authorizer.callbacks();

    callbacks.update_tips({
        let path = path.clone();
        let sender = sender.clone();
        move |updated_ref, oid1, oid2| {
            trace!(
                "updated local references {:?} {:?} {:?}",
                updated_ref,
                oid1,
                oid2
            );
            sender
                .send_blocking(crate::Event::Toast((String::from(updated_ref), true)))
                .expect("cant send through channel");
            match get_upstream(path.clone()) {
                Ok(head) => {
                    sender
                        .send_blocking(crate::Event::Upstream(Some(head)))
                        .expect("Could not send through channel");
                }
                Err(err) => {
                    debug!("cant get Upstream {:?}", err);
                    sender
                        .send_blocking(crate::Event::Upstream(None))
                        .expect("Could not send through channel");
                }
            }
            true
        }
    });

    set_remote_callbacks(&mut callbacks);
    opts.remote_callbacks(callbacks);

    remote.fetch(&[&branch_data.local_name()], Some(&mut opts), None)?;

    let upstream = branch.upstream()?;

    let branch_data = BranchData::from_branch(&upstream, git2::BranchType::Remote)
        .unwrap()
        .unwrap();
    merge::branch(
        path.clone(),
        branch_data,
        false,
        sender.clone(),
        Some(defer),
    )?;
    Ok(())
}

#[derive(Debug, Default, Clone)]
pub struct RemoteDetail {
    pub name: String,
    pub url: String,
    // pub push_url: String,
    pub refspecs: Vec<String>,
    // pub push_refspecs: Vec<String>,
}

impl From<git2::Remote<'_>> for RemoteDetail {
    fn from(remote: git2::Remote) -> RemoteDetail {
        let mut rd = RemoteDetail::default();
        if let Some(name) = remote.name() {
            rd.name = name.to_string();
        }
        if let Some(url) = remote.url() {
            rd.url = url.to_string();
        }
        // if let Some(url) = remote.pushurl() {
        //     rd.push_url = url.to_string();
        // }
        for r in remote.refspecs() {
            if let Some(refspec) = r.str() {
                rd.refspecs.push(refspec.to_string());
            }
        }
        // if let Ok(refspecs) = remote.push_refspecs() {
        //     for pr in &refspecs {
        //         if let Some(refspec) = pr {
        //             rd.push_refspecs.push(refspec.to_string());
        //         }
        //     }
        // }
        rd
    }
}

pub fn list(path: PathBuf) -> Result<Vec<RemoteDetail>, git2::Error> {
    let repo = git2::Repository::open(path.clone())?;
    let mut remotes: Vec<RemoteDetail> = Vec::new();
    for remote_name in (&repo.remotes()?).into_iter().flatten() {
        let remote = repo.find_remote(remote_name)?;
        remotes.push(remote.into());
    }
    Ok(remotes)
}

pub fn add(path: PathBuf, name: String, url: String) -> Result<Option<RemoteDetail>, git2::Error> {
    let repo = git2::Repository::open(path.clone())?;
    let remote = repo.remote(&name, &url)?;
    Ok(Some(remote.into()))
}

pub fn delete(path: PathBuf, name: String) -> Result<bool, git2::Error> {
    let repo = git2::Repository::open(path.clone())?;
    repo.remote_delete(&name)?;
    Ok(true)
}

pub fn edit(
    path: PathBuf,
    name: String,
    remote: RemoteDetail,
) -> Result<Option<RemoteDetail>, git2::Error> {
    let repo = git2::Repository::open(path.clone())?;
    let git_remote = repo.find_remote(&name)?;
    if let Some(name) = git_remote.name() {
        if name != remote.name {
            repo.remote_rename(name, &remote.name)?;
            return Ok(Some(repo.find_remote(&remote.name)?.into()));
        }
        if let Some(url) = git_remote.url() {
            if url != remote.url {
                repo.remote_set_url(name, &remote.url)?;
                return Ok(Some(repo.find_remote(&remote.name)?.into()));
            }
        }
    }
    Ok(None)
}
