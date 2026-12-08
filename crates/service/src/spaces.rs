//! The projects' own spaces as the state directory keeps them (#21): which
//! WebKit store holds each one's logins, and the tabs it had open. A space
//! outlives its agents, the app and this service, so each change is written
//! at once; only the person's delete removes one.

use std::collections::HashMap;
use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clast_browser_engine::{Context as _, Engine};
use clast_browser_protocol::{
    ErrorBody, ErrorCode, Event, GrantEntry, JoinScope, Provenance, Reply, SessionIdentity,
};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::{RecvError, TryRecvError};

use crate::hosted::Ctx;
use crate::{
    Access, Grant, Service, Stream, WorkspaceEntry, digest, err, identity, lock, pairing,
    random_hex, sessions, tab_lifecycle, webkit_unavailable, workspaces,
};

/// The least time between two saves of one space's tabs: a page that keeps
/// changing its URL is not written each time.
const SAVE_EVERY: Duration = Duration::from_millis(250);

/// The file in the state directory, readable by its user only: tab URLs can
/// carry credentials.
const FILE: &str = "spaces.json";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Space {
    pub(crate) project: String,
    /// The persistent WebKit store with its cookies and site storage.
    pub(crate) store: String,
    pub(crate) created_ms: u64,
    pub(crate) identity: SessionIdentity,
    /// Its open tabs' URLs and titles, in order.
    pub(crate) tabs: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Kept {
    spaces: Vec<Space>,
    /// Stores of deleted spaces no running app has removed yet.
    #[serde(default)]
    forget: Vec<String>,
}

pub(crate) struct Spaces {
    path: PathBuf,
    kept: Mutex<Kept>,
}

impl Spaces {
    /// Reads the file. One that cannot be read is set aside, never
    /// overwritten: it names the stores the logins are in.
    pub(crate) fn load(state_dir: &Path) -> Self {
        let path = state_dir.join(FILE);
        let read = std::fs::read(&path).and_then(|b| Ok(serde_json::from_slice(&b)?));
        let kept = read.unwrap_or_else(|e| {
            if e.kind() != io::ErrorKind::NotFound {
                let aside = path.with_extension("json.unreadable");
                eprintln!(
                    "clast-browserd: {}: {e}; kept as {}",
                    path.display(),
                    aside.display()
                );
                let _ = std::fs::rename(&path, &aside);
            }
            Kept::default()
        });
        Self {
            path,
            kept: Mutex::new(kept),
        }
    }

    pub(crate) fn all(&self) -> Vec<Space> {
        lock(&self.kept).spaces.clone()
    }

    pub(crate) fn add(&self, space: Space) -> io::Result<()> {
        self.change(|kept| kept.spaces.push(space))
    }

    /// Replaces what is kept of the space in `space.store`; nothing once it
    /// was deleted.
    pub(crate) fn update(&self, space: Space) -> io::Result<()> {
        self.change(|kept| {
            if let Some(known) = kept.spaces.iter_mut().find(|s| s.store == space.store) {
                *known = space;
            }
        })
    }

    /// Deletes the space in `store`, whose site data an app still has to
    /// remove ([`Spaces::forgotten`]).
    pub(crate) fn delete(&self, store: &str) -> io::Result<()> {
        self.change(|kept| {
            kept.spaces.retain(|s| s.store != store);
            kept.forget.push(store.to_owned());
        })
    }

    /// The deleted spaces' stores no app has taken yet.
    pub(crate) fn to_forget(&self) -> Vec<String> {
        lock(&self.kept).forget.clone()
    }

    /// An app took the request to remove `store`.
    pub(crate) fn forgotten(&self, store: &str) -> io::Result<()> {
        self.change(|kept| kept.forget.retain(|s| s != store))
    }

    /// Applies `change` and writes the file if it changed anything. What
    /// could not be written is not applied either, so the next change tries
    /// again.
    fn change(&self, change: impl FnOnce(&mut Kept)) -> io::Result<()> {
        let mut kept = lock(&self.kept);
        let mut next = kept.clone();
        change(&mut next);
        if next == *kept {
            return Ok(());
        }
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let temporary = self.path.with_extension("json.tmp");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(&serde_json::to_vec(&next)?)?;
        file.sync_all()?;
        std::fs::rename(&temporary, &self.path)?;
        *kept = next;
        Ok(())
    }
}

type Entry<E> = Arc<WorkspaceEntry<Ctx<<E as Engine>::Context>>>;
type Grants<E> = HashMap<[u8; 32], Grant<Ctx<<E as Engine>::Context>>>;

impl<E: Engine> Service<E> {
    /// Whether this service reaches the Mac app that hosts spaces.
    pub(crate) fn can_open_spaces(&self) -> Result<(), ErrorBody> {
        if lock(&self.webkit).is_some() {
            return Ok(());
        }
        let why = "an agent's own space needs the Mac app, which this service cannot reach";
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

    /// Admits `who` to its project's own space, which is made if the
    /// project has none, under a grant for `scope`. `window` let it in;
    /// when the person was not asked (not `prompted`), it hears who joined.
    pub(crate) async fn join_space(
        &self,
        window: &Entry<E>,
        who: pairing::Requester,
        scope: Option<JoinScope>,
        prompted: bool,
    ) -> Result<Reply, ErrorBody> {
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
        let space = self.open_space(&mut grants, &project)?;
        let name = who.name.clone();
        let replaced = space.pairing.issue(who, scope, prompted, approval)?;
        let paired = Access::Paired(grant.clone());
        grants.insert(d, Grant::Workspace(space.clone(), paired));
        drop(grants);
        self.forget_grants(&replaced).await;
        self.end_this_time(space.clone(), grant.clone());
        if !prompted {
            window.events.send(Event::Joined {
                grant: grant.clone(),
                name,
                project: Some(project),
                own_space: true,
            });
        }
        Ok(Reply::Joined {
            workspace: space.id.clone(),
            grant,
            token,
        })
    }

    fn open_space(&self, grants: &mut Grants<E>, project: &str) -> Result<Entry<E>, ErrorBody> {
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
            project: project.to_owned(),
            store: random_hex()[..32].to_owned(),
            created_ms: sessions::unix_ms(),
            identity: identity::assign(&taken, None, None, &mut lock(&self.recent_colors)),
            tabs: Vec::new(),
        };
        // Kept first: a space whose store no file names loses its logins
        // with this service.
        self.spaces.add(space.clone()).map_err(|e| {
            let e = format!("the project's space cannot be kept: {e}");
            err(ErrorCode::Engine, &e)
        })?;
        Ok(self.list_space(grants, space))
    }

    /// Makes `space` a session. No app hosts it yet: its first call hands it
    /// to one ([`Service::rehost_webkit`]), as after the app quit.
    fn list_space(&self, grants: &mut Grants<E>, space: Space) -> Entry<E> {
        let events = Stream::new();
        let tabs = Arc::new(Mutex::new(tab_lifecycle::Tabs::default()));
        let (binding, hosted) = self.hosted_binding(&events, &tabs);
        hosted.restore(space.tabs);
        let identity = Arc::new(Mutex::new(space.identity));
        // `Explicit`: never ended by `sessions.keep_settled`.
        let session =
            sessions::Session::made_at(space.created_ms, Provenance::Explicit, None, identity);
        let entry = Arc::new(WorkspaceEntry {
            hosted: Some(hosted),
            service_host: true,
            webkit_store: Some(space.store),
            space: Some(space.project),
            ..self.new_entry(events, tabs, binding, session)
        });
        // Its agents hold join grants. This one, whose token nobody has,
        // lists the session.
        let agent = Grant::Workspace(entry.clone(), Access::Agent);
        grants.insert(digest(&random_hex()), agent);
        self.keep_tabs(&entry);
        entry
    }

    /// Saves the space's tabs whenever they change, until it ends.
    fn keep_tabs(&self, ws: &Entry<E>) {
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
    }

    /// Writes what the next service needs of `ws`; nothing unless it is a
    /// space.
    async fn save_space(&self, ws: &WorkspaceEntry<Ctx<E::Context>>) {
        let (Some(project), Some(store), Some(hosted)) = (&ws.space, &ws.webkit_store, &ws.hosted)
        else {
            return;
        };
        let tabs = hosted.list_tabs().await.unwrap_or_default();
        let tabs = tabs
            .into_iter()
            .map(|(tab, info)| {
                let (mut url, mut title) = (info.url, info.title);
                // Values a secret workflow typed there are never written: a
                // URL that carries one keeps its site only.
                if let Some(typed) = ws.events.tab_secrets.typed(&tab.0) {
                    let before = url.clone();
                    typed.str(&mut url);
                    typed.str(&mut title);
                    if url != before {
                        url = crate::origin(&before);
                    }
                }
                (url, title)
            })
            .collect();
        let saved = self.spaces.update(Space {
            project: project.clone(),
            store: store.clone(),
            created_ms: ws.session.created_ms,
            identity: ws.session.identity(),
            tabs,
        });
        if let Err(e) = saved {
            eprintln!("clast-browserd: the tabs of {project}'s space were not saved: {e}");
        }
    }

    /// Takes `ws`, which the person deleted, out of what the next service
    /// finds; nothing unless it is a space.
    pub(crate) fn delete_space(&self, ws: &WorkspaceEntry<Ctx<E::Context>>) {
        if let (Some(project), Some(store)) = (&ws.space, &ws.webkit_store)
            && let Err(e) = self.spaces.delete(store)
        {
            eprintln!("clast-browserd: {project}'s space was not deleted from the disk: {e}");
        }
    }

    /// Tells the running app to remove the deleted spaces' site data. With
    /// none running it stays due, and the next app to register as the
    /// profile host removes it.
    pub(crate) async fn forget_deleted(&self) {
        let launcher = lock(&self.webkit).clone();
        let Some(launcher) = launcher else { return };
        for store in self.spaces.to_forget() {
            if launcher.forget(&store).await
                && let Err(e) = self.spaces.forgotten(&store)
            {
                eprintln!("clast-browserd: a deleted space stays listed: {e}");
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
            .find_map(|w| w.pairing.revoke(grant).ok())
            .ok_or_else(|| err(ErrorCode::UnknownJoin, "no grant has that id"))
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn space(project: &str, store: &str) -> Space {
        Space {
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
        }
    }

    #[test]
    fn spaces_are_read_back_and_a_deleted_one_stays_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let spaces = Spaces::load(dir.path());
        spaces.add(space("/a", "1")).unwrap();
        spaces.add(space("/b", "2")).unwrap();
        let mode = std::fs::metadata(dir.path().join(FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        spaces.delete("1").unwrap();
        // A save that was under way when the person deleted it.
        spaces.update(space("/a", "1")).unwrap();

        let again = Spaces::load(dir.path());
        assert_eq!(again.all(), [space("/b", "2")]);
        assert_eq!(again.to_forget(), ["1"]);
        again.forgotten("1").unwrap();
        assert!(Spaces::load(dir.path()).to_forget().is_empty());
    }

    #[test]
    fn an_unreadable_file_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE), "{\"spaces\": [oops").unwrap();
        let spaces = Spaces::load(dir.path());
        spaces.add(space("/a", "1")).unwrap();
        let aside = dir.path().join("spaces.json.unreadable");
        assert!(std::fs::read_to_string(aside).unwrap().contains("oops"));
    }
}
