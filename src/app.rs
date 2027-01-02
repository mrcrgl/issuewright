//! The review app: a GitHub App whose installation tokens reviewer sessions
//! use. GitHub doesn't count an approval from a PR's author, and issuewright's
//! sessions open PRs under the user's account, so an approval that branch
//! protection accepts has to come from another identity.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::Serialize;
use serde_json::{Value, json};

use crate::config::ReviewAppConfig;
use crate::github::{Gh, Reader};
use crate::http;

const API: &str = "https://api.github.com";

pub struct ReviewApp {
    app_id: u64,
    key: EncodingKey,
    /// The app's slug; its reviews are signed `<slug>[bot]`.
    pub slug: String,
    /// The app's `contents` permission (`read`, `write`). GitHub counts an
    /// app's approval toward required reviews only with `write`.
    pub contents: String,
    http: ureq::Agent,
}

#[derive(Serialize)]
struct Claims {
    iat: i64,
    exp: i64,
    iss: String,
}

impl ReviewApp {
    /// Reads the private key and asks GitHub who the app is, which also
    /// proves the key and the app id belong together.
    pub fn load(cfg: &ReviewAppConfig) -> Result<Self> {
        let pem = read_key(cfg)?;
        let key = EncodingKey::from_rsa_pem(pem.as_bytes())
            .context("review_app: the private key is not an RSA PEM key")?;
        let http = crate::http::agent();
        let mut app = Self {
            app_id: cfg.app_id,
            key,
            slug: String::new(),
            contents: String::new(),
            http,
        };
        let me = app
            .get("/app", &app.jwt()?)
            .context("review_app: GitHub refused the app's credentials")?
            .context("review_app: GitHub doesn't know this app id")?;
        app.slug = me["slug"]
            .as_str()
            .context("review_app: GET /app returned no slug")?
            .to_string();
        app.contents = me["permissions"]["contents"]
            .as_str()
            .unwrap_or("none")
            .to_string();
        Ok(app)
    }

    /// The login the app's reviews carry.
    pub fn bot_login(&self) -> String {
        format!("{}[bot]", self.slug)
    }

    /// A JWT that authenticates as the app itself, valid for nine minutes.
    fn jwt(&self) -> Result<String> {
        let now = jiff::Timestamp::now().as_second();
        let claims = Claims {
            // A minute back, against clock drift.
            iat: now - 60,
            exp: now + 9 * 60,
            iss: self.app_id.to_string(),
        };
        Ok(jsonwebtoken::encode(
            &Header::new(Algorithm::RS256),
            &claims,
            &self.key,
        )?)
    }

    /// The app's installation on `repo` (`owner/name`), if it has one.
    pub fn installation(&self, repo: &str) -> Result<Option<u64>> {
        Ok(self
            .get(&format!("/repos/{repo}/installation"), &self.jwt()?)?
            .and_then(|v| v["id"].as_u64()))
    }

    /// An installation token limited to `repo`, valid for one hour.
    pub fn token(&self, repo: &str) -> Result<String> {
        let id = self
            .installation(repo)?
            .with_context(|| format!("the review app isn't installed on {repo}"))?;
        let name = repo.rsplit('/').next().unwrap_or(repo);
        let v = http::json(
            self.http
                .post(format!("{API}/app/installations/{id}/access_tokens"))
                .header("Authorization", &format!("Bearer {}", self.jwt()?))
                .header("Accept", "application/vnd.github+json")
                .send_json(json!({ "repositories": [name] })),
        )
        .with_context(|| format!("creating an installation token for {repo}"))?;
        Ok(v["token"]
            .as_str()
            .context("no token in the response")?
            .to_string())
    }

    /// A token for every repository of `owner`'s installation, and when it
    /// expires (after an hour). `None` when the app isn't installed there.
    pub fn owner_token(&self, owner: &str) -> Result<Option<(String, jiff::Timestamp)>> {
        let jwt = self.jwt()?;
        let Some(inst) = self.get(&format!("/users/{owner}/installation"), &jwt)? else {
            return Ok(None);
        };
        let id = inst["id"].as_u64().context("no installation id")?;
        let v = http::json(
            self.http
                .post(format!("{API}/app/installations/{id}/access_tokens"))
                .header("Authorization", &format!("Bearer {jwt}"))
                .header("Accept", "application/vnd.github+json")
                .send_empty(),
        )
        .with_context(|| format!("creating an installation token for {owner}"))?;
        let token = v["token"].as_str().context("no token in the response")?;
        let expires = v["expires_at"]
            .as_str()
            .context("no expires_at in the response")?
            .parse()?;
        Ok(Some((token.to_string(), expires)))
    }

    /// GET with the app's JWT. `None` on 404.
    fn get(&self, path: &str, jwt: &str) -> Result<Option<Value>> {
        http::json_or_404(
            self.http
                .get(format!("{API}{path}"))
                .header("Authorization", &format!("Bearer {jwt}"))
                .header("Accept", "application/vnd.github+json")
                .call(),
        )
        .with_context(|| format!("GET {path}"))
    }
}

/// Installation tokens per repository owner, for reading as the app: each
/// installation has a rate limit of its own, apart from the user's, which
/// every session of the user shares.
#[derive(Default)]
pub struct AppTokens {
    /// Lowercased owner: the token and when to stop using it, or `None`
    /// (read as the user) until then.
    cached: RefCell<BTreeMap<String, (Option<Gh>, jiff::Timestamp)>>,
    /// Why an owner is read as the user after all, once per failure.
    failures: RefCell<Vec<String>>,
}

/// A token is renewed this long before it expires.
const RENEW_BEFORE: jiff::SignedDuration = jiff::SignedDuration::from_mins(10);
/// An owner without the app, or whose token couldn't be had, is asked again
/// after this long.
const RETRY_AFTER: jiff::SignedDuration = jiff::SignedDuration::from_mins(10);

impl AppTokens {
    /// Forgets every token, e.g. for another app.
    pub fn clear(&self) {
        self.cached.borrow_mut().clear();
    }

    /// Why owners were read as the user since the last call.
    pub fn take_failures(&self) -> Vec<String> {
        std::mem::take(&mut self.failures.borrow_mut())
    }

    /// The reader for `app`, falling back to `user`.
    pub fn reader<'a>(&'a self, app: Option<&'a ReviewApp>, user: &'a Gh) -> AppReader<'a> {
        AppReader {
            app,
            user,
            tokens: self,
        }
    }
}

/// Reads as the app's installation on a repository's owner, or as the user
/// where the app isn't installed or has no token.
pub struct AppReader<'a> {
    app: Option<&'a ReviewApp>,
    user: &'a Gh,
    tokens: &'a AppTokens,
}

impl Reader for AppReader<'_> {
    fn gh_for(&self, owner: &str) -> Gh {
        let Some(app) = self.app else {
            return self.user.clone();
        };
        let key = owner.to_lowercase();
        let now = jiff::Timestamp::now();
        if let Some((gh, until)) = self.tokens.cached.borrow().get(&key)
            && now < *until
        {
            return gh.clone().unwrap_or_else(|| self.user.clone());
        }
        let (gh, until) = match app.owner_token(owner) {
            Ok(Some((token, expires))) => (
                Some(self.user.with_other_token(token)),
                expires - RENEW_BEFORE,
            ),
            Ok(None) => (None, now + RETRY_AFTER),
            Err(e) => {
                self.tokens
                    .failures
                    .borrow_mut()
                    .push(format!("{owner}: {e:#}"));
                (None, now + RETRY_AFTER)
            }
        };
        self.tokens
            .cached
            .borrow_mut()
            .insert(key, (gh.clone(), until));
        gh.unwrap_or_else(|| self.user.clone())
    }
}

fn read_key(cfg: &ReviewAppConfig) -> Result<String> {
    match (&cfg.private_key, &cfg.private_key_command) {
        (Some(p), None) => read_key_file(p),
        (None, Some(cmd)) => {
            let out = std::process::Command::new("sh")
                .args(["-c", cmd])
                .output()?;
            if !out.status.success() {
                bail!(
                    "review_app.private_key_command failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Ok(String::from_utf8(out.stdout)?)
        }
        _ => bail!("review_app needs exactly one of private_key and private_key_command"),
    }
}

fn read_key_file(p: &Path) -> Result<String> {
    std::fs::read_to_string(p)
        .with_context(|| format!("reading review_app.private_key {}", p.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Live check of reading as the app: `ISSUEWRIGHT_LIVE_CONFIG=<config.toml>
    /// cargo test live_app_reads -- --ignored --nocapture`. Reads the config's
    /// repositories as the app and prints who read each owner.
    #[test]
    #[ignore]
    fn live_app_reads() {
        let path = std::env::var("ISSUEWRIGHT_LIVE_CONFIG").unwrap();
        let cfg = crate::config::Config::load(Path::new(&path)).unwrap();
        let app = ReviewApp::load(cfg.review_app.as_ref().unwrap()).unwrap();
        let user = Gh::new(cfg.gh_user.as_deref()).unwrap();
        let tokens = AppTokens::default();
        let reader = tokens.reader(Some(&app), &user);
        let repos: Vec<String> = cfg.repos.iter().map(|r| r.name.clone()).collect();
        let snap = crate::github::SnapshotCache::default()
            .fetch(&reader, &repos)
            .unwrap();
        let mut owners: Vec<&str> = repos.iter().filter_map(|r| r.split('/').next()).collect();
        owners.sort_unstable();
        owners.dedup();
        for o in owners {
            let app_read = reader.gh_for(o).token() != user.token();
            println!("{o}: {}", if app_read { "the app" } else { "the user" });
        }
        println!(
            "{} issues, {} PRs, failures {:?}",
            snap.issues.len(),
            snap.prs.len(),
            tokens.take_failures()
        );
    }

    /// jsonwebtoken 12 panics at the first signature unless exactly one
    /// crypto backend feature is enabled.
    #[test]
    fn jsonwebtoken_has_a_crypto_backend() {
        let claims = Claims {
            iat: 0,
            exp: 1,
            iss: "1".into(),
        };
        let key = EncodingKey::from_secret(b"test").unwrap();
        assert!(jsonwebtoken::encode(&Header::new(Algorithm::HS256), &claims, &key).is_ok());
    }

    #[test]
    fn needs_exactly_one_key_source() {
        let both = ReviewAppConfig {
            app_id: 1,
            private_key: Some("/k.pem".into()),
            private_key_command: Some("cat /k.pem".into()),
        };
        assert!(read_key(&both).is_err());
        let none = ReviewAppConfig {
            app_id: 1,
            private_key: None,
            private_key_command: None,
        };
        assert!(read_key(&none).is_err());
        let cmd = ReviewAppConfig {
            app_id: 1,
            private_key: None,
            private_key_command: Some("printf pem".into()),
        };
        assert_eq!(read_key(&cmd).unwrap(), "pem");
    }
}
