//! Running steps without an agent in the loop (feature `automation`):
//! workflows, saved workflows and their replays, the evidence they capture,
//! saved test sign-ins, session journals, and receipts of changes.

use std::collections::BTreeMap;

use crate::{
    CertificateHosts, Client, JournalCursor, JournalDay, JournalEvent, NetworkConditions, Op,
    PageScriptResult, Receipt, Reply, RequestRule, RequestRules, Result, Screenshot, SecretValue,
    SetupItem, Snapshot, Tab, TestSetup, TestSignIn, WorkflowReport, WorkflowStep, unexpected,
};

impl Client {
    /// Workflows, replays, journals and receipts.
    pub fn automation(&mut self) -> Automation<'_> {
        Automation(self)
    }
}

/// Runs workflows and reads what became of changes; from
/// [`Client::automation`]. Each call uses the handle up:
/// `client.automation().workflow(..)`.
pub struct Automation<'a>(&'a mut Client);

/// What [`Automation::journal_save`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedWorkflow {
    /// The file, on the service's machine.
    pub path: String,
    pub steps: u32,
    /// The `value_N` variables a replay needs.
    pub variables: Vec<String>,
    /// The `secret_N` references a replay needs.
    pub secrets: Vec<String>,
}

/// Evidence a workflow captured, from [`Automation::evidence`].
#[derive(Debug, Clone)]
pub enum Evidence {
    Snapshot(Snapshot),
    /// PNG bytes of the viewport.
    Screenshot(Screenshot),
}

impl Automation<'_> {
    /// Accepts self-signed certificates of `host`, on any port, in this
    /// workspace. Only this machine's own, over loopback, each named exactly:
    /// `localhost`, a name under it, a loopback address or a name that
    /// resolves to loopback alone. It reaches no other workspace and ends
    /// with this one. Only in a private test workspace
    /// ([`WorkspaceOptions::private_test`](crate::WorkspaceOptions::private_test));
    /// Chromium only.
    pub async fn add_certificate_host(self, host: &str) -> Result<CertificateHosts> {
        let host = host.to_owned();
        self.certificate_hosts(Op::AddCertificateHost { host })
            .await
    }

    /// Stops accepting them for `host`, or with `None` for every host. A
    /// connection that is still open stays usable until it closes.
    pub async fn remove_certificate_hosts(self, host: Option<&str>) -> Result<CertificateHosts> {
        let host = host.map(str::to_owned);
        self.certificate_hosts(Op::RemoveCertificateHosts { host })
            .await
    }

    /// The hosts whose self-signed certificates this workspace accepts.
    pub async fn list_certificate_hosts(self) -> Result<CertificateHosts> {
        self.certificate_hosts(Op::ListCertificateHosts).await
    }

    async fn certificate_hosts(self, op: Op) -> Result<CertificateHosts> {
        match self.0.request(op).await? {
            Reply::CertificateHosts(hosts) => Ok(hosts),
            other => Err(unexpected(other)),
        }
    }

    /// Evaluate JavaScript in a private test tab and await its marked outcome.
    /// A missing timeout uses the service default of 5000 ms.
    pub async fn run_page_script(
        self,
        tab: &Tab,
        source: &str,
        timeout_ms: Option<u64>,
    ) -> Result<PageScriptResult> {
        match self
            .0
            .request(Op::RunPageScript {
                tab: tab.0.clone(),
                source: SecretValue(source.to_owned()),
                timeout_ms,
            })
            .await?
        {
            Reply::PageScript(value) => Ok(value),
            other => Err(unexpected(other)),
        }
    }

    /// Keeps what signs this workspace in to `origins`
    /// (`scheme://host[:port]`) for another private test workspace: the
    /// cookies they are sent and their localStorage. The service keeps it on
    /// its machine; whoever has the reply's `id` can restore it. Only in a
    /// private test workspace
    /// ([`WorkspaceOptions::private_test`](crate::WorkspaceOptions::private_test));
    /// Chromium only.
    pub async fn save_test_sign_in(
        self,
        origins: impl IntoIterator<Item = impl Into<String>>,
    ) -> Result<TestSignIn> {
        let origins = origins.into_iter().map(Into::into).collect();
        self.test_sign_in(Op::SaveTestSignIn { origins }).await
    }

    /// Writes the saved sign-in `id` into this private test workspace, all
    /// of it or nothing. Call it before the workspace opens a tab.
    pub async fn restore_test_sign_in(self, id: &str) -> Result<TestSignIn> {
        let id = SecretValue(id.to_owned());
        self.test_sign_in(Op::RestoreTestSignIn { id }).await
    }

    /// Deletes the saved sign-in `id`. Workspaces that restored it keep it.
    pub async fn delete_test_sign_in(self, id: &str) -> Result<()> {
        let id = SecretValue(id.to_owned());
        self.0.done(Op::DeleteTestSignIn { id }).await
    }

    async fn test_sign_in(self, op: Op) -> Result<TestSignIn> {
        match self.0.request(op).await? {
            Reply::TestSignIn(saved) => Ok(saved),
            other => Err(unexpected(other)),
        }
    }

    /// Runs `steps` on the tab in one request, stopping at the first that
    /// fails and is not optional. A failed step, also one naming an unknown
    /// tab, is part of the report; an error means no step ran (malformed
    /// steps, a tab from an earlier browser) or the connection failed.
    pub async fn workflow(
        self,
        tab: &Tab,
        steps: impl IntoIterator<Item = impl Into<WorkflowStep>>,
    ) -> Result<WorkflowReport> {
        self.workflow_with_secrets(tab, steps, BTreeMap::new())
            .await
    }

    /// [`Automation::workflow`] with `secrets` that its type, fill and paste
    /// steps name with [`Text::Secret`](crate::Text::Secret). The report,
    /// its evidence, and the workspace's events while it runs show each
    /// value as `[secret]`, and it captures no screenshot.
    pub async fn workflow_with_secrets(
        self,
        tab: &Tab,
        steps: impl IntoIterator<Item = impl Into<WorkflowStep>>,
        secrets: BTreeMap<String, SecretValue>,
    ) -> Result<WorkflowReport> {
        match self
            .0
            .request(Op::Workflow {
                tab: tab.0.clone(),
                steps: steps.into_iter().map(Into::into).collect(),
                secrets,
            })
            .await?
        {
            Reply::Workflow(report) => Ok(*report),
            other => Err(unexpected(other)),
        }
    }

    /// Has the tab's next documents start with `item`, or sets a cookie in
    /// the workspace: before the page's own first script, and for a cookie
    /// before the first request. Only in a private test workspace
    /// ([`WorkspaceOptions::private_test`](crate::WorkspaceOptions::private_test));
    /// Chromium only.
    pub async fn add_test_setup(self, tab: &Tab, item: SetupItem) -> Result<TestSetup> {
        let tab = tab.0.clone();
        self.test_setup(Op::AddTestSetup { tab, item }).await
    }

    /// Removes the waiting item `id`, or with `None` all the tab has. What
    /// was written already stays.
    pub async fn remove_test_setup(self, tab: &Tab, id: Option<&str>) -> Result<TestSetup> {
        let (tab, id) = (tab.0.clone(), id.map(str::to_owned));
        self.test_setup(Op::RemoveTestSetup { tab, id }).await
    }

    /// The tab's startup scripts and the storage it has not written yet.
    pub async fn list_test_setup(self, tab: &Tab) -> Result<TestSetup> {
        let tab = tab.0.clone();
        self.test_setup(Op::ListTestSetup { tab }).await
    }

    async fn test_setup(self, op: Op) -> Result<TestSetup> {
        match self.0.request(op).await? {
            Reply::TestSetup(setup) => Ok(setup),
            other => Err(unexpected(other)),
        }
    }

    /// Puts the tab offline, on a slow connection or back online, in place of
    /// what it was on. This connection and other tabs keep theirs, except that
    /// tabs of one site share its service worker, and the page's popup of the
    /// same site its `navigator.onLine`. Only in a private test
    /// workspace
    /// ([`WorkspaceOptions::private_test`](crate::WorkspaceOptions::private_test));
    /// Chromium only.
    pub async fn emulate_network(self, tab: &Tab, network: NetworkConditions) -> Result<()> {
        let tab = tab.0.clone();
        self.0.done(Op::EmulateNetwork { tab, network }).await
    }

    /// Answers, stops or changes the tab's requests that match `rule`, tried
    /// before the rules the tab has. It stays until removed, and reaches no
    /// other tab. Only in a private test workspace
    /// ([`WorkspaceOptions::private_test`](crate::WorkspaceOptions::private_test));
    /// Chromium only.
    pub async fn add_request_rule(self, tab: &Tab, rule: RequestRule) -> Result<RequestRules> {
        let tab = tab.0.clone();
        self.request_rules(Op::AddRequestRule { tab, rule }).await
    }

    /// Removes the rule `id`, or with `None` all the tab has.
    pub async fn remove_request_rules(self, tab: &Tab, id: Option<&str>) -> Result<RequestRules> {
        let (tab, id) = (tab.0.clone(), id.map(str::to_owned));
        self.request_rules(Op::RemoveRequestRules { tab, id }).await
    }

    /// The tab's request rules, in the order they are tried, with how many
    /// requests each applied to.
    pub async fn list_request_rules(self, tab: &Tab) -> Result<RequestRules> {
        let tab = tab.0.clone();
        self.request_rules(Op::ListRequestRules { tab }).await
    }

    async fn request_rules(self, op: Op) -> Result<RequestRules> {
        match self.0.request(op).await? {
            Reply::RequestRules(rules) => Ok(rules),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: runs the workflow saved as `name` in workspace `session`
    /// on the tab (a new one when `None`, named by the report's `tab`),
    /// without an agent: its report is a [`Automation::workflow`]'s. `vars`
    /// gives each `value_N` its text, `secrets` each `secret_N` its value
    /// (shown as `[secret]` everywhere, as a workflow's are). A variable left
    /// out stops the run at the step that needs it, as a failed step.
    pub async fn run_saved(
        self,
        session: &str,
        tab: Option<&Tab>,
        name: &str,
        vars: BTreeMap<String, String>,
        secrets: BTreeMap<String, SecretValue>,
    ) -> Result<WorkflowReport> {
        match self
            .0
            .request(Op::RunSaved {
                session: session.to_owned(),
                tab: tab.map(|t| t.0.clone()),
                name: name.to_owned(),
                vars,
                secrets,
            })
            .await?
        {
            Reply::Workflow(report) => Ok(*report),
            other => Err(unexpected(other)),
        }
    }

    /// Evidence a workflow of this workspace captured, by its handle.
    pub async fn evidence(self, handle: &str) -> Result<Evidence> {
        self.evidence_in(None, handle).await
    }

    /// Owner only: evidence of a replay ([`Automation::run_saved`]) in
    /// workspace `session`, by its handle.
    pub async fn session_evidence(self, session: &str, handle: &str) -> Result<Evidence> {
        self.evidence_in(Some(session), handle).await
    }

    async fn evidence_in(self, session: Option<&str>, handle: &str) -> Result<Evidence> {
        match self
            .0
            .request(Op::Evidence {
                handle: handle.to_owned(),
                session: session.map(str::to_owned),
            })
            .await?
        {
            Reply::Snapshot(s) => Ok(Evidence::Snapshot(s)),
            Reply::Screenshot {
                png_base64,
                revision,
                element,
                note_capture,
            } => Screenshot::decode(png_base64, revision, element, note_capture)
                .map(Evidence::Screenshot),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: the UTC days and event counts of retained session journals.
    pub async fn journal_list(self) -> Result<Vec<JournalDay>> {
        match self.0.request(Op::JournalList).await? {
            Reply::JournalList { days } => Ok(days),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: one page of retained events in a session, oldest first.
    pub async fn journal_show(
        self,
        session: &str,
        cursor: Option<JournalCursor>,
    ) -> Result<(Vec<JournalEvent>, Option<JournalCursor>)> {
        match self
            .0
            .request(Op::JournalShow {
                session: session.to_owned(),
                cursor,
            })
            .await?
        {
            Reply::JournalShow { events, next } => Ok((events, next)),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: saves the retained events of `session` from event id
    /// `from` to `to` as the replayable workflow `name`.
    pub async fn journal_save(
        self,
        session: &str,
        from: &str,
        to: &str,
        name: &str,
        force: bool,
    ) -> Result<SavedWorkflow> {
        match self
            .0
            .request(Op::JournalSave {
                session: session.to_owned(),
                from: from.to_owned(),
                to: to.to_owned(),
                name: name.to_owned(),
                force,
            })
            .await?
        {
            Reply::JournalSaved {
                path,
                steps,
                variables,
                secrets,
            } => Ok(SavedWorkflow {
                path,
                steps,
                variables,
                secrets,
            }),
            other => Err(unexpected(other)),
        }
    }

    /// What became of the change sent with `action`
    /// ([`Client::set_action`]); [`ReceiptState::NotFound`](crate::ReceiptState::NotFound)
    /// when the workspace never received it in the last
    /// [`RECEIPT_TTL_MS`](crate::RECEIPT_TTL_MS).
    pub async fn receipt(self, action: &str) -> Result<Receipt> {
        let op = Op::Receipt {
            action: action.to_owned(),
        };
        match self.0.request(op).await? {
            Reply::Receipt(receipt) => Ok(receipt),
            other => Err(unexpected(other)),
        }
    }
}
