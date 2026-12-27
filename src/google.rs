//! Sign-in with Google, for the one account that owns the notes.

use std::env;

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Url};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::access::random_hex;

const AUTHORIZE: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN: &str = "https://oauth2.googleapis.com/token";
const USER: &str = "https://openidconnect.googleapis.com/v1/userinfo";

#[derive(Clone)]
pub struct Google {
    client_id: String,
    client_secret: String,
    /// The only account that may sign in.
    owner: String,
    redirect: String,
    http: Client,
}

/// A sign-in on its way through Google. The browser keeps `state` and
/// `verifier` in a cookie until it comes back.
pub struct Trip {
    pub url: String,
    pub state: String,
    pub verifier: String,
}

#[derive(Deserialize)]
struct Tokens {
    access_token: String,
}

/// The account that `Tokens::access_token` belongs to.
#[derive(Deserialize)]
struct User {
    email: String,
    email_verified: bool,
}

impl Google {
    /// None unless all three settings are there.
    pub fn from_env(url: &str) -> Option<Self> {
        let setting = |name| env::var(name).ok().filter(|value| !value.is_empty());
        let owner = setting("MEMORY_OWNER")?;
        Some(Self {
            client_id: setting("MEMORY_GOOGLE_ID")?,
            client_secret: setting("MEMORY_GOOGLE_SECRET")?,
            owner: owner.to_lowercase(),
            redirect: format!("{url}/signin/callback"),
            http: Client::new(),
        })
    }

    pub fn start(&self) -> Trip {
        let state = random_hex();
        let verifier = random_hex();
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier));
        let query = [
            ("client_id", self.client_id.as_str()),
            ("redirect_uri", &self.redirect),
            ("response_type", "code"),
            ("scope", "openid email"),
            ("state", &state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("prompt", "select_account"),
        ];
        let url = Url::parse_with_params(AUTHORIZE, query).expect("the address is a constant");
        Trip {
            url: url.into(),
            state,
            verifier,
        }
    }

    /// Checks that whoever came back from Google with this code is the owner.
    pub async fn finish(&self, code: &str, verifier: &str) -> Result<()> {
        let form = [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", verifier),
            ("client_id", &self.client_id),
            ("client_secret", &self.client_secret),
            ("redirect_uri", &self.redirect),
        ];
        let response = self.http.post(TOKEN).form(&form).send().await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            bail!("Google answered {status}: {body}");
        }
        let tokens: Tokens = response.json().await.context("reading Google's answer")?;
        let request = self.http.get(USER).bearer_auth(tokens.access_token);
        let response = request.send().await?.error_for_status()?;
        let user: User = response.json().await.context("reading the account")?;
        if !self.owns(&user) {
            bail!("{} doesn't own these notes", user.email);
        }
        Ok(())
    }

    fn owns(&self, user: &User) -> bool {
        user.email_verified && user.email.to_lowercase() == self.owner
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_owners_verified_address_counts() {
        let google = Google {
            client_id: String::new(),
            client_secret: String::new(),
            owner: "me@example.com".to_string(),
            redirect: String::new(),
            http: Client::new(),
        };
        let user = |email: &str, email_verified| User {
            email: email.to_string(),
            email_verified,
        };
        assert!(google.owns(&user("Me@Example.com", true)));
        assert!(!google.owns(&user("me@example.com", false)));
        assert!(!google.owns(&user("you@example.com", true)));
    }
}
