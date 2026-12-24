//! The projects' own spaces as the state directory keeps them (#21): which
//! WebKit store holds each one's logins, and the tabs it had open. A space
//! outlives its agents, the app and this service, so each change is written
//! at once; only the person's delete removes one.

use clast_browser_os::files::Private as _;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clast_browser_engine::{Context as _, CookieKey, DynContext};
use clast_browser_engine_hosted::{key_of_wire, wire_key};
use clast_browser_protocol::{
    BrowserApp, ErrorBody, ErrorCode, Event, GrantEntry, JoinScope, Provenance, Reply,
    SessionIdentity, SiteCookieKey,
};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::{RecvError, TryRecvError};

use crate::hosted::Ctx;
use crate::{
    Access, Grant, Service, Stream, WorkspaceEntry, digest, drop_ended_marks, err, identity, lock,
    pairing, random_hex, secrets, sessions, tab_lifecycle, webkit_host, webkit_unavailable,
    workspaces,
};

/// The least time between two saves of one space's tabs: a page that keeps
/// changing its URL is not written each time.
const SAVE_EVERY: Duration = Duration::from_millis(250);

/// The file in the state directory, readable by its user only: tab URLs can
/// carry credentials.
const FILE: &str = "spaces.json";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Space {
    /// Its session's id, `w<id>`, the same in every service: a delete the
    /// person confirmed never reaches another project's space.
    pub(crate) id: u64,
    pub(crate) project: String,
    /// The persistent WebKit store with its cookies and site storage.
    pub(crate) store: String,
    pub(crate) created_ms: u64,
    pub(crate) identity: SessionIdentity,
    /// Its open tabs' URLs and titles, in order.
    pub(crate) tabs: Vec<(String, String)>,
    /// The person let an agent in from a window on their profile: from then
    /// on `sessions.auto_allow_join` no longer opens it.
    pub(crate) asks: bool,
    /// The cookies in the store that came from the person's site sign-ins,
    /// never their values: the next service has them deleted.
    #[serde(default)]
    pub(crate) copied: Vec<SiteCookieKey>,
}

/// The store of a deleted space or an ended WebKit workspace.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Deleted {
    store: String,
    /// An app could not remove it: the next app tries again. The store
    /// stays listed until an app says it is gone.
    told: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Kept {
    spaces: Vec<Space>,
    deleted: Vec<Deleted>,
    /// The highest id a space ever had; none is used twice.
    last_id: u64,
    /// The stores of the running WebKit workspaces that are no space. They
    /// end with the service, so the next one deletes those it finds here.
    #[serde(default)]
    workspaces: Vec<String>,
    /// The registered app that holds a store, by store. The Mac app holds
    /// those with no entry. No other app can open or delete a store: each
    /// has its own in its own container.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    apps: BTreeMap<String, BrowserApp>,
}

impl Kept {
    /// Puts `store`, whose space or workspace is gone, up for removal.
    fn discard(&mut self, store: String) {
        self.deleted.push(Deleted { store, told: false });
    }

    fn held_by(&mut self, store: &str, app: Option<&BrowserApp>) {
        if let Some(app) = app {
            self.apps.insert(store.to_owned(), app.clone());
        }
    }
}

#[derive(Default)]
struct State {
    kept: Kept,
    /// Stores of deleted spaces that are still closing: an app may be opening
    /// one, so none is told to remove it yet.
    closing: BTreeSet<String>,
    /// The last write failed: the next change writes it too.
    unwritten: bool,
    /// The file could be neither read nor set aside, so nothing is written
    /// over it.
    unreadable: bool,
}

pub(crate) struct Spaces {
    path: PathBuf,
    state: Mutex<State>,
    /// Held from reading a space's tabs until they are written, so an older
    /// list never replaces a newer one.
    saving: tokio::sync::Mutex<()>,
    /// Held while an app is told of deleted spaces, so no two calls tell the
    /// same app of one store and count it as two apps.
    telling: tokio::sync::Mutex<()>,
}

impl Spaces {
    /// Reads the file. One that cannot be read is set aside, never
    /// overwritten: it names the stores the logins are in.
    pub(crate) fn load(state_dir: &Path) -> Self {
        let path = state_dir.join(FILE);
        let mut state = State::default();
        match std::fs::read(&path).and_then(|b| Ok(serde_json::from_slice(&b)?)) {
            Ok(kept) => state.kept = kept,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                let now = sessions::unix_ms();
                let aside = path.with_extension(format!("{now}.unreadable"));
                let moved = std::fs::rename(&path, &aside);
                state.unreadable = moved.is_err();
                // Past every id the lost file could name.
                state.kept.last_id = now;
                state.unwritten = true;
                let path = path.display();
                match moved {
                    Ok(()) => {
                        eprintln!("clast-browserd: {path}: {e}; kept as {}", aside.display());
                    }
                    Err(_) => eprintln!("clast-browserd: {path}: {e}; no space can be opened"),
                }
            }
        }
        let spaces = Self {
            path,
            state: Mutex::new(state),
            saving: tokio::sync::Mutex::default(),
            telling: tokio::sync::Mutex::default(),
        };
        let _ = spaces.change(|kept| {
            for store in std::mem::take(&mut kept.workspaces) {
                kept.discard(store);
            }
        });
        spaces
    }

    /// Writes what an earlier write could not.
    fn flush(&self) -> io::Result<()> {
        self.change(|_| {})
    }

    pub(crate) fn all(&self) -> Vec<Space> {
        lock(&self.state).kept.spaces.clone()
    }

    /// The highest session id a space has or had.
    pub(crate) fn last_workspace(&self) -> u64 {
        lock(&self.state).kept.last_id
    }

    /// Keeps a new space, held by the registered `app`, or fails and keeps
    /// nothing of it.
    pub(crate) fn add(&self, space: Space, app: Option<&BrowserApp>) -> io::Result<()> {
        let store = space.store.clone();
        let added = self.change(|kept| {
            kept.last_id = kept.last_id.max(space.id);
            kept.spaces.push(space);
            kept.held_by(&store, app);
        });
        if added.is_err() {
            let kept = &mut lock(&self.state).kept;
            kept.spaces.retain(|s| s.store != store);
            kept.apps.remove(&store);
        }
        added
    }

    /// Changes what is kept of the space in `store`; nothing once it was
    /// deleted.
    fn update(&self, store: &str, change: impl FnOnce(&mut Space)) -> io::Result<()> {
        self.change(|kept| {
            if let Some(space) = kept.spaces.iter_mut().find(|s| s.store == store) {
                change(space);
            }
        })
    }

    /// Whether the space in `store` needs the person's approval each time
    /// ([`Space::asks`]).
    fn asks(&self, store: &str) -> bool {
        let state = lock(&self.state);
        state.kept.spaces.iter().any(|s| s.store == store && s.asks)
    }

    /// Deletes the space in `store`, whose site data an app still has to
    /// remove. A delete that could not be written holds in this service and
    /// is written with the next change.
    pub(crate) fn delete(&self, store: &str) -> io::Result<()> {
        self.change(|kept| {
            kept.spaces.retain(|s| s.store != store);
            kept.discard(store.to_owned());
        })
    }

    /// Keeps the store of a WebKit workspace that is no space, before the
    /// registered `app` or the Mac app opens it.
    pub(crate) fn add_workspace(&self, store: &str, app: Option<&BrowserApp>) -> io::Result<()> {
        self.change(|kept| {
            kept.workspaces.push(store.to_owned());
            kept.held_by(store, app);
        })
    }

    /// The registered app that holds `store`; `None` for the Mac app.
    fn app_of(&self, store: &str) -> Option<BrowserApp> {
        lock(&self.state).kept.apps.get(store).cloned()
    }

    /// The app that holds a store and listens on `socket`.
    pub(crate) fn app_on(&self, socket: &Path) -> Option<BrowserApp> {
        let state = lock(&self.state);
        state
            .kept
            .apps
            .values()
            .find(|a| a.socket == socket)
            .cloned()
    }

    /// `app` was registered: its program may have moved since it took the
    /// stores it holds. The socket says that it is the same app.
    pub(crate) fn app_moved(&self, app: &BrowserApp) -> io::Result<()> {
        self.change(|kept| {
            for held in kept.apps.values_mut().filter(|a| a.socket == app.socket) {
                *held = app.clone();
            }
        })
    }

    /// The deleted space in `store` is closed, after any handoff.
    pub(crate) fn closed(&self, store: &str) {
        lock(&self.state).closing.remove(store);
    }

    /// The workspace in `store` ended: an app still has to remove its site
    /// data. Nothing when it ended before.
    pub(crate) fn end_workspace(&self, store: &str) -> io::Result<()> {
        self.change(|kept| {
            if let Some(at) = kept.workspaces.iter().position(|s| s == store) {
                let store = kept.workspaces.swap_remove(at);
                kept.discard(store);
            }
        })
    }

    /// The stores to tell an app to remove: those no app failed to remove
    /// and, for a `new_app`, the others once more. None while the last write
    /// failed: a delete the disk does not have yet could come undone.
    fn to_forget(&self, new_app: bool) -> Vec<String> {
        let state = lock(&self.state);
        if state.unwritten {
            return Vec::new();
        }
        let due = state.kept.deleted.iter();
        due.filter(|d| (new_app || !d.told) && !state.closing.contains(&d.store))
            .map(|d| d.store.clone())
            .collect()
    }

    /// An app removed `store`, or could not (`removed` false).
    fn told(&self, store: &str, removed: bool) -> io::Result<()> {
        self.change(|kept| {
            if removed {
                kept.deleted.retain(|d| d.store != store);
                kept.apps.remove(store);
            }
            for deleted in kept.deleted.iter_mut().filter(|d| d.store == store) {
                deleted.told = true;
            }
        })
    }

    /// Applies `change` and writes the file if it changed anything, or the
    /// last write failed.
    fn change(&self, change: impl FnOnce(&mut Kept)) -> io::Result<()> {
        let mut state = lock(&self.state);
        if state.unreadable {
            let e = format!("{} cannot be read", self.path.display());
            return Err(io::Error::other(e));
        }
        let before = state.kept.clone();
        change(&mut state.kept);
        if state.kept == before && !state.unwritten {
            return Ok(());
        }
        let written = self.write(&state.kept);
        state.unwritten = written.is_err();
        written
    }

    fn write(&self, kept: &Kept) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let temporary = self.path.with_extension("json.tmp");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .private()
            .open(&temporary)?;
        file.write_all(&serde_json::to_vec(kept)?)?;
        file.sync_all()?;
        std::fs::rename(&temporary, &self.path)
    }
}

/// Why an agent is let into a space.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    /// The person just approved it, for this long.
    Approved(Option<JoinScope>),
    /// An "always for this project" approval, checked again as the grant is
    /// issued: the person may have revoked it meanwhile.
    Always,
    /// `sessions.auto_allow_join`, outside the person's profile.
    Auto,
}

/// A tab's URL and title as they may be written: without the values a
/// secret workflow typed in it. A URL that carries one keeps its site only,
/// or nothing when the site does too.
fn written(typed: &secrets::Redactor, url: String, mut title: String) -> (String, String) {
    let shows = |text: &str| {
        let mut redacted = text.to_owned();
        typed.str(&mut redacted);
        redacted != text
    };
    typed.str(&mut title);
    if !shows(&url) {
        return (url, title);
    }
    let site = crate::origin(&url);
    let plain = site.contains("://") && !site.contains('@') && !shows(&site);
    let url = if plain { site } else { "about:blank".into() };
    (url, title)
}

fn not_kept(e: &io::Error) -> ErrorBody {
    let e = format!("the project's space cannot be kept: {e}");
    err(ErrorCode::Engine, &e)
}

type Entry = Arc<WorkspaceEntry<Ctx<DynContext>>>;
type Grants = HashMap<[u8; 32], Grant<Ctx<DynContext>>>;

impl Service {
    /// Whether this service reaches the Mac app that hosts spaces.
    pub(crate) fn can_open_spaces(&self) -> Result<(), ErrorBody> {
        let why = if lock(&self.webkit).is_none() {
            "an agent's own space needs the Mac app, which this service cannot reach"
        } else if !webkit_host::persistent_stores() {
            "an agent's own space needs macOS 14, which can keep its logins"
        } else {
            return Ok(());
        };
        Err(webkit_unavailable(ErrorCode::Unsupported, why))
    }

    /// Lists the spaces an earlier service kept, settled and hosted by no
    /// app until an agent joins or the person looks. Call once, before
    /// serving and after [`Service::set_webkit_host`].
    pub async fn restore_spaces(&self) {
        if self.can_open_spaces().is_err() {
            return;
        }
        let mut grants = self.grants.write().await;
        for space in self.spaces.all() {
            self.list_space(&mut grants, space).session.settle();
        }
    }

    /// Admits `who` to its project's own space through `window`, which hears
    /// who joined unless the person was just asked. The space is made if the
    /// project has none. `None` when `how` does not cover this space (any
    /// more): the person must be asked.
    pub(crate) async fn join_space(
        &self,
        window: &Entry,
        who: pairing::Requester,
        how: Admission,
    ) -> Result<Option<Reply>, ErrorBody> {
        let approval = self.mint_grant();
        let (grant, token, d) = (
            approval.grant.clone(),
            approval.token.clone(),
            approval.digest,
        );
        let project = who.project.clone().unwrap_or_default();
        // One lock from the lookup to the grant: two agents of a project
        // get one space, and none is let into a space being deleted.
        let mut grants = self.grants.write().await;
        let known = workspaces(&*grants)
            .into_iter()
            .find(|w| w.space.as_ref() == Some(&project));
        // Checked before the space is made or wakes up for nobody.
        let covered = match (how, &known) {
            (Admission::Approved(_), _) | (Admission::Auto, None) => true,
            (Admission::Auto, Some(space)) => !self
                .spaces
                .asks(space.webkit_store.as_deref().unwrap_or_default()),
            (Admission::Always, known) => known.as_ref().is_some_and(|s| s.pairing.always(&who)),
        };
        if !covered {
            return Ok(None);
        }
        let space = self.open_space(&mut grants, &project)?;
        let store = space.webkit_store.as_deref().unwrap_or_default();
        let name = who.name.clone();
        let prompted = matches!(how, Admission::Approved(_));
        // Before the grant: the next service must know that this space asks.
        if prompted && window.pairing.is_profile() {
            let kept = self.spaces.update(store, |space| space.asks = true);
            kept.map_err(|e| not_kept(&e))?;
        }
        let Some(replaced) = space.pairing.issue(who, how, approval)? else {
            return Ok(None);
        };
        let paired = Access::Paired(grant.clone());
        grants.insert(d, Grant::Workspace(space.clone(), paired));
        drop(grants);
        self.forget_grants(&space, &replaced).await;
        self.end_this_time(space.clone(), grant.clone());
        if !prompted {
            window.events.send(Event::Joined {
                grant: grant.clone(),
                name,
                project: Some(project),
                own_space: true,
            });
        }
        Ok(Some(Reply::Joined {
            workspace: space.id.clone(),
            grant,
            token,
        }))
    }

    fn open_space(&self, grants: &mut Grants, project: &str) -> Result<Entry, ErrorBody> {
        self.can_open_spaces()?;
        let live = workspaces(grants);
        if let Some(space) = live.iter().find(|w| w.space.as_deref() == Some(project)) {
            if space.session.open() {
                return Ok(space.clone());
            }
            let e = "the person is deleting this project's space; ask again in a few seconds";
            return Err(err(ErrorCode::Busy, e));
        }
        let taken: Vec<_> = live.iter().map(|w| w.session.identity()).collect();
        let space = Space {
            id: self.next_id(),
            project: project.to_owned(),
            store: random_hex()[..32].to_owned(),
            created_ms: sessions::unix_ms(),
            identity: identity::assign(&taken, None, None, &mut lock(&self.recent_colors)),
            tabs: Vec::new(),
            asks: false,
            copied: Vec::new(),
        };
        // Kept first: a space whose store no file names loses its logins
        // with this service.
        let added = self.spaces.add(space.clone(), self.app.get().as_ref());
        added.map_err(|e| not_kept(&e))?;
        Ok(self.list_space(grants, space))
    }

    /// Makes `space` a session. No app hosts it yet: its first call hands it
    /// to one ([`Service::rehost_webkit`]), as after the app quit.
    fn list_space(&self, grants: &mut Grants, space: Space) -> Entry {
        let events = Stream::new();
        let tabs = Arc::new(Mutex::new(tab_lifecycle::Tabs::default()));
        let (binding, hosted) = self.hosted_binding(&events, &tabs);
        // Site sign-in approvals end with the service that held them.
        hosted.doom_cookies(space.copied.iter().map(key_of_wire));
        hosted.restore(space.tabs);
        let identity = Arc::new(Mutex::new(space.identity));
        // `Explicit`: never ended by `sessions.keep_settled`.
        let session =
            sessions::Session::made_at(space.created_ms, Provenance::Explicit, None, identity);
        let entry = Arc::new(WorkspaceEntry {
            hosted: Some(hosted),
            service_host: true,
            app: self.spaces.app_of(&space.store),
            webkit_store: Some(space.store),
            space: Some(space.project),
            ..self.new_entry(space.id, events, tabs, binding, session)
        });
        // Its agents hold join grants. This one, whose token nobody has,
        // lists the session.
        let agent = Grant::Workspace(entry.clone(), Access::Agent);
        grants.insert(digest(&random_hex()), agent);
        self.keep_tabs(&entry);
        entry
    }

    /// Saves the space's tabs whenever they change, until it ends.
    fn keep_tabs(&self, ws: &Entry) {
        let (service, weak) = (self.me.clone(), Arc::downgrade(ws));
        let mut events = ws.events.sender.subscribe();
        tokio::spawn(async move {
            while !matches!(events.recv().await, Err(RecvError::Closed)) {
                // One save covers all that happened until now.
                while !matches!(
                    events.try_recv(),
                    Err(TryRecvError::Empty | TryRecvError::Closed)
                ) {}
                let (Some(service), Some(ws)) = (service.upgrade(), weak.upgrade()) else {
                    return;
                };
                service.save_space(&ws).await;
                drop((service, ws));
                tokio::time::sleep(SAVE_EVERY).await;
            }
        });
    }

    /// Saves every space's last changes before the daemon exits.
    pub async fn save_spaces(&self) {
        for ws in workspaces(&*self.grants.read().await) {
            self.save_space(&ws).await;
        }
        // A delete is owed even when no space is left.
        if let Err(e) = self.spaces.flush() {
            eprintln!("clast-browserd: the spaces were not saved: {e}");
        }
    }

    /// Writes what the next service needs of `ws`; nothing unless it is a
    /// space.
    async fn save_space(&self, ws: &WorkspaceEntry<Ctx<DynContext>>) {
        let (Some(project), Some(store), Some(hosted)) = (&ws.space, &ws.webkit_store, &ws.hosted)
        else {
            return;
        };
        let _one = self.spaces.saving.lock().await;
        let Ok(tabs) = hosted.list_tabs().await else {
            return;
        };
        let tabs = tabs
            .into_iter()
            .map(|(tab, info)| match ws.events.tab_secrets.typed(&tab.0) {
                Some(typed) => written(&typed, info.url, info.title),
                None => (info.url, info.title),
            })
            .collect();
        let saved = self.spaces.update(store, |space| {
            space.identity = ws.session.identity();
            space.tabs = tabs;
        });
        if let Err(e) = saved {
            eprintln!("clast-browserd: the tabs of {project}'s space were not saved: {e}");
        }
    }

    /// Writes which cookies in `ws`'s store came from site sign-ins: the
    /// `owners`' ones, those an app still has to delete, and those about to
    /// be written. Nothing unless `ws` is a space. Call with its ownership
    /// lock held.
    pub(crate) fn keep_copied(
        &self,
        ws: &WorkspaceEntry<Ctx<DynContext>>,
        owners: &HashMap<CookieKey, String>,
        writing: &[CookieKey],
    ) -> Result<(), ErrorBody> {
        let (Some(_), Some(store), Some(hosted)) = (&ws.space, &ws.webkit_store, &ws.hosted) else {
            return Ok(());
        };
        let doomed = hosted.doomed_cookies();
        let keys: BTreeSet<_> = owners.keys().chain(&doomed).chain(writing).collect();
        let copied = keys.into_iter().map(wire_key).collect();
        let kept = self.spaces.update(store, |space| space.copied = copied);
        kept.map_err(|e| not_kept(&e))
    }

    /// [`Service::keep_copied`] after a change. A write that fails is made
    /// up for by the next one; until then the file names more than it must.
    pub(crate) fn save_copied(
        &self,
        ws: &WorkspaceEntry<Ctx<DynContext>>,
        owners: &HashMap<CookieKey, String>,
    ) {
        if let Err(e) = self.keep_copied(ws, owners, &[]) {
            eprintln!("clast-browserd: {}", e.message);
        }
    }

    /// Once the app that just attached to `ws` deleted the cookies it was
    /// told to, takes them off the disk too: a later sign-in in the space
    /// may set them again, and is the space's own.
    pub(crate) fn settle_copied(&self, ws: &Entry) {
        if ws.space.is_none() {
            return;
        }
        let (service, ws) = (self.me.clone(), ws.clone());
        tokio::spawn(async move {
            let Some(hosted) = &ws.hosted else { return };
            hosted.attach_deletes_settled().await;
            let owners = ws.cookie_owners.lock().await;
            if let Some(service) = service.upgrade() {
                service.save_copied(&ws, &owners);
            }
        });
    }

    /// Takes `ws`, which the person deleted, out of what the next service
    /// finds; nothing unless it is a space.
    pub(crate) fn delete_space(&self, ws: &WorkspaceEntry<Ctx<DynContext>>) {
        let (Some(project), Some(store)) = (&ws.space, &ws.webkit_store) else {
            return;
        };
        lock(&self.spaces.state).closing.insert(store.clone());
        if let Err(e) = self.spaces.delete(store) {
            eprintln!("clast-browserd: {project}'s space was not deleted from the disk: {e}");
        }
    }

    /// Tells each running app to remove the site data it holds of deleted
    /// spaces and ended workspaces. While an app does not run, its part stays
    /// due until one registers as the profile host (`new_app`) or a
    /// registered app takes a workspace ([`Service::forget_held_by`]).
    pub(crate) async fn forget_deleted(&self, new_app: bool) {
        self.forget_due(new_app, |_| true).await;
    }

    /// The registered `app` runs now: tells it of the stores it still holds,
    /// also of those it could not remove before.
    pub(crate) async fn forget_held_by(&self, app: &BrowserApp) {
        self.forget_due(true, |held| held.is_some_and(|h| h.socket == app.socket))
            .await;
    }

    async fn forget_due(&self, new_app: bool, by: impl Fn(Option<&BrowserApp>) -> bool) {
        let _one = self.spaces.telling.lock().await;
        if self.spaces.flush().is_err() {
            return;
        }
        for store in self.spaces.to_forget(new_app) {
            let app = self.spaces.app_of(&store);
            if !by(app.as_ref()) {
                continue;
            }
            let Some(launcher) = self.launcher(app.as_ref()) else {
                continue;
            };
            let Some(removed) = launcher.forget(&store).await else {
                continue;
            };
            if let Err(e) = self.spaces.told(&store, removed) {
                eprintln!("clast-browserd: a removed store stays listed: {e}");
            }
        }
    }

    /// The grants to every project's own space. They belong to no window,
    /// so each window's list shows them.
    pub(crate) async fn space_grants(&self) -> Vec<GrantEntry> {
        let all = workspaces(&*self.grants.read().await);
        let spaces = all.iter().filter(|w| w.space.is_some());
        let mut grants: Vec<_> = spaces
            .flat_map(|w| w.pairing.grants())
            .map(|g| GrantEntry {
                own_space: true,
                // Unique in its space only, whose tabs no window lists.
                mark: None,
                ..g
            })
            .collect();
        grants.sort_by(|a, b| a.grant.cmp(&b.grant));
        grants
    }

    /// Revokes a grant to a project's own space; the space stays.
    pub(crate) async fn revoke_in_spaces(&self, grant: &str) -> Result<Vec<[u8; 32]>, ErrorBody> {
        let all = workspaces(&*self.grants.read().await);
        all.iter()
            .filter(|w| w.space.is_some())
            .find_map(|w| {
                let ended = w.pairing.revoke(grant).ok()?;
                drop_ended_marks(w);
                Some(ended)
            })
            .ok_or_else(|| err(ErrorCode::UnknownJoin, "no grant has that id"))
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn space(project: &str, store: &str) -> Space {
        Space {
            id: store.parse().unwrap(),
            asks: false,
            project: project.into(),
            store: store.into(),
            created_ms: 5,
            identity: SessionIdentity {
                color: 1,
                glyph: "Ab".into(),
                silhouette: 2,
                avatar_seed: "00".into(),
                recipe: 1,
            },
            tabs: vec![("https://a.test/".into(), "A".into())],
            copied: Vec::new(),
        }
    }

    #[test]
    fn spaces_are_read_back_and_a_deleted_one_stays_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let spaces = Spaces::load(dir.path());
        spaces.add(space("/a", "1"), None).unwrap();
        spaces.add(space("/b", "2"), None).unwrap();
        #[cfg(unix)]
        {
            let file = std::fs::metadata(dir.path().join(FILE)).unwrap();
            assert_eq!(file.permissions().mode() & 0o777, 0o600);
        }
        spaces.delete("2").unwrap();
        // A save that was under way when the person deleted it.
        spaces.update("2", |s| s.tabs.clear()).unwrap();

        let again = Spaces::load(dir.path());
        assert_eq!(again.all(), [space("/a", "1")]);
        assert_eq!(again.last_workspace(), 2, "its id is not used again");
        assert_eq!(again.to_forget(false), ["2"]);
        // #255: an app that could not remove it leaves it listed, and the
        // next app tries again.
        again.told("2", false).unwrap();
        assert!(again.to_forget(false).is_empty());
        let next = Spaces::load(dir.path());
        assert_eq!(next.to_forget(true), ["2"]);
        next.told("2", false).unwrap();
        assert_eq!(Spaces::load(dir.path()).to_forget(true), ["2"]);
        // Only an app that removed it drops it from the list.
        next.told("2", true).unwrap();
        assert!(Spaces::load(dir.path()).to_forget(true).is_empty());
    }

    /// A workspace's store is removed once it ended, or once the service that
    /// ran it is gone; a space's never is.
    #[test]
    fn the_next_service_removes_the_stores_of_workspaces() {
        let dir = tempfile::tempdir().unwrap();
        // As an earlier version wrote it.
        let old = r#"{"spaces":[],"deleted":[],"last_id":0}"#;
        std::fs::write(dir.path().join(FILE), old).unwrap();
        let spaces = Spaces::load(dir.path());
        spaces.add(space("/a", "1"), None).unwrap();
        spaces.add_workspace("ended", None).unwrap();
        spaces.add_workspace("left", None).unwrap();
        spaces.end_workspace("ended").unwrap();
        // A failed start ends it twice.
        spaces.end_workspace("ended").unwrap();
        assert_eq!(spaces.to_forget(true), ["ended"]);

        let next = Spaces::load(dir.path());
        assert_eq!(next.all(), [space("/a", "1")]);
        assert_eq!(next.to_forget(false), ["ended", "left"]);
        assert_eq!(
            Spaces::load(dir.path()).to_forget(false),
            ["ended", "left"],
            "listed once, however many services start"
        );
    }

    /// Only the app that made a store can delete it, so the next service
    /// still knows which one that was, until the store is gone.
    #[test]
    fn a_store_stays_with_the_app_that_holds_it() {
        let dir = tempfile::tempdir().unwrap();
        let app = BrowserApp {
            program: "/a/app".into(),
            args: Vec::new(),
            socket: "/a/app.sock".into(),
        };
        let spaces = Spaces::load(dir.path());
        spaces.add(space("/a", "1"), Some(&app)).unwrap();
        spaces.add(space("/b", "2"), None).unwrap();
        spaces.add_workspace("left", Some(&app)).unwrap();

        let next = Spaces::load(dir.path());
        assert_eq!(next.app_of("1").as_ref(), Some(&app));
        assert_eq!(next.app_of("2"), None);
        assert_eq!(next.to_forget(false), ["left"]);
        next.told("left", false).unwrap();
        assert_eq!(next.app_of("left").as_ref(), Some(&app));
        next.told("left", true).unwrap();
        assert_eq!(next.app_of("left"), None);
        next.delete("1").unwrap();
        assert_eq!(next.app_of("1").as_ref(), Some(&app), "still to remove");

        // While its space closes, an app may still be opening it.
        assert_eq!(next.to_forget(false), ["1"]);
        lock(&next.state).closing.insert("1".into());
        assert!(next.to_forget(true).is_empty());
        next.closed("1");
        assert_eq!(next.to_forget(false), ["1"]);
    }

    /// While the directory cannot be written a new space is refused, and a
    /// delete holds and is written with the next change.
    #[test]
    fn a_failed_write_brings_no_deleted_space_back() {
        let dir = tempfile::tempdir().unwrap();
        let spaces = Spaces::load(dir.path());
        spaces.add(space("/a", "1"), None).unwrap();
        let blocked = dir.path().join("spaces.json.tmp");
        std::fs::create_dir(&blocked).unwrap();
        assert!(spaces.delete("1").is_err());
        assert!(spaces.to_forget(true).is_empty(), "not written yet");
        assert!(spaces.add(space("/b", "2"), None).is_err());
        assert!(spaces.all().is_empty());
        std::fs::remove_dir(&blocked).unwrap();
        spaces.flush().unwrap();
        let again = Spaces::load(dir.path());
        assert!(again.all().is_empty());
        assert_eq!(again.to_forget(false), ["1"]);
    }

    #[test]
    fn an_unreadable_file_is_set_aside_or_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        std::fs::write(&file, "{\"spaces\": [oops").unwrap();
        // No id the lost file could name comes back, in no later service.
        let past = Spaces::load(dir.path()).last_workspace();
        assert!(past > 1_000_000_000_000, "{past}");
        let spaces = Spaces::load(dir.path());
        assert_eq!(spaces.last_workspace(), past);
        spaces.add(space("/a", "1"), None).unwrap();
        let aside = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "unreadable"))
            .unwrap();
        assert!(std::fs::read_to_string(aside).unwrap().contains("oops"));

        std::fs::write(&file, "oops").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        // Windows moves no file that is open without leave to delete it.
        #[cfg(windows)]
        let open = std::os::windows::fs::OpenOptionsExt::share_mode(
            std::fs::OpenOptions::new().read(true),
            3,
        )
        .open(&file)
        .unwrap();
        let stuck = Spaces::load(dir.path());
        #[cfg(windows)]
        drop(open);
        #[cfg(unix)]
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        // Root writes to a read-only directory.
        if lock(&stuck.state).unreadable {
            assert!(stuck.add(space("/b", "2"), None).is_err());
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "oops");
        }
    }

    #[test]
    fn a_typed_secret_is_never_written() {
        let typed = secrets::Redactor::from_values(["hunter2secret"].into_iter()).unwrap();
        let saved = |url: &str| written(&typed, url.into(), "a hunter2secret b".into());
        let (url, title) = saved("https://a.test/in?q=1");
        assert_eq!(url, "https://a.test/in?q=1");
        assert!(!title.contains("hunter2secret"));
        assert_eq!(saved("https://a.test/?p=hunter2secret").0, "https://a.test");
        for url in [
            "https://me:hunter2secret@a.test/",
            "https://hunter2secret.a.test/",
            "data:text/html,hunter2secret",
        ] {
            assert_eq!(saved(url).0, "about:blank", "{url}");
        }
    }
}
