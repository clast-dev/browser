//! Signing in as the person (feature `signin`): copying a site's sign-in
//! from the profile, filling a saved login, and the approvals behind both.

use crate::{Client, LoginField, Op, Reply, Result, SigninEntry, SigninScope, Tab, unexpected};

impl Client {
    /// Site sign-ins and saved login fills.
    pub fn signin(&mut self) -> Signin<'_> {
        Signin(self)
    }
}

/// Signs in as the person; from [`Client::signin`]. Each call uses the
/// handle up: `client.signin().fill_login(..)`.
pub struct Signin<'a>(&'a mut Client);

/// What [`Signin::request_site_signin`] copied: `copied` cookies the
/// workspace's browser now holds as the profile does, and the names of
/// those it refused.
#[derive(Debug, Clone, PartialEq)]
pub struct SiteSignin {
    pub scope: SigninScope,
    pub copied: u64,
    pub refused: Vec<String>,
}

/// What [`Signin::fill_login`] filled: the saved login `username` of
/// `site` into a `field`. `value` is `[secret]` for a password field and
/// the username for a username field: the password never reaches the
/// service or the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginFill {
    pub site: String,
    pub username: String,
    pub value: String,
    pub field: LoginField,
}

impl Signin<'_> {
    /// An agent's connection: asks the person to copy their sign-in to
    /// `site`, a registrable domain, from the profile into this workspace,
    /// and waits for the copy (at most about 60 s for the person).
    /// `project` is the agent's project path, which the person can approve
    /// "always" ([`SigninScope::Project`]).
    pub async fn request_site_signin(
        self,
        site: &str,
        project: Option<&str>,
    ) -> Result<SiteSignin> {
        let op = Op::RequestSiteSignin {
            site: site.to_owned(),
            project: project.map(str::to_owned),
        };
        match self.0.request(op).await? {
            Reply::SiteSignin {
                scope,
                copied,
                refused,
            } => Ok(SiteSignin {
                scope,
                copied,
                refused,
            }),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: the site sign-in approvals in force.
    pub async fn list_site_signins(self) -> Result<Vec<SigninEntry>> {
        match self.0.request(Op::ListSiteSignins).await? {
            Reply::SiteSignins { approvals } => Ok(approvals),
            other => Err(unexpected(other)),
        }
    }

    /// Owner only: ends a site sign-in approval; returns once the cookies
    /// its copies own are gone.
    pub async fn revoke_site_signin(self, approval: &str) -> Result<()> {
        let approval = approval.to_owned();
        self.0.done(Op::RevokeSiteSignin { approval }).await
    }

    /// An agent joined to a profile window by a grant: fills a saved login
    /// into the password field behind `r`, in the person's browser, and
    /// waits for the person's approval when the first fill for the site, or
    /// several saved logins, ask for one (at most about 60 s). The password
    /// stays in the Keychain and the host: the reply shows `[secret]` for a
    /// password field and the username for a username field. A
    /// page that navigated, or replaced the field, meanwhile answers
    /// [`ErrorCode::StaleRef`](crate::ErrorCode::StaleRef) and nothing is
    /// filled.
    pub async fn fill_login(self, tab: &Tab, r: &str) -> Result<LoginFill> {
        let op = Op::FillLogin {
            tab: tab.0.clone(),
            r#ref: r.to_owned(),
        };
        match self.0.request(op).await? {
            Reply::LoginFilled {
                site,
                username,
                value,
                field,
            } => Ok(LoginFill {
                site,
                username,
                value,
                field,
            }),
            other => Err(unexpected(other)),
        }
    }
}

/// A site sign-in of `site` as one line for an agent or a person: what was
/// copied, for how long, and what the browser refused. The MCP adapter and
/// the CLI both print it.
pub fn describe_site_signin(site: &str, s: &SiteSignin) -> String {
    let scope = match s.scope {
        SigninScope::ThisTime => {
            "this time (until 2 minutes after this session's last connection closes, at most 24 hours)"
        }
        SigninScope::Site => "always for this site, until the person revokes it",
        SigninScope::Project => "always for this project, until the person revokes it",
        SigninScope::Unknown => "for a scope this version does not know",
    };
    let plural = if s.copied == 1 { "" } else { "s" };
    let mut text = format!(
        "signed in to {site}: copied {} cookie{plural}, approved {scope}",
        s.copied
    );
    if !s.refused.is_empty() {
        let names = s.refused.join(", ");
        text.push_str(&format!("; refused {}: {names}", s.refused.len()));
    }
    text
}

/// A saved-login fill as one line for an agent or a person. The MCP adapter
/// and the CLI both print it. The password is never in it.
pub fn describe_login_fill(f: &LoginFill) -> String {
    match f.field {
        LoginField::Password => format!(
            "filled the saved login {} of {} into the password field; the password stays hidden: {}",
            f.username, f.site, f.value
        ),
        LoginField::Username => format!(
            "filled the username {} of the saved login of {} into the username field; fill_login on the password field of the next page fills the same login",
            f.username, f.site
        ),
    }
}
