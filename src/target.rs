//! Your app's address, given with `--forward`.

use std::fmt;
use std::str::FromStr;

use hyper::Uri;
use hyper::http::uri::{Authority, Scheme};

#[derive(Clone, Debug)]
pub struct Target {
    scheme: Scheme,
    authority: Authority,
    path: String,
}

impl Target {
    /// Adds the path that a sender called. The host always stays the one from
    /// `--forward`, whatever the path contains.
    pub fn join(&self, path: &str) -> Result<Uri, hyper::http::Error> {
        let (path, query) = match path.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (path, None),
        };
        let mut joined = match path {
            // Nothing to add.
            "/" => self.path.clone(),
            _ => self.path.strip_suffix('/').unwrap_or(&self.path).to_owned() + path,
        };
        if let Some(query) = query {
            joined.push('?');
            joined.push_str(query);
        }
        Uri::builder()
            .scheme(self.scheme.clone())
            .authority(self.authority.clone())
            .path_and_query(joined)
            .build()
    }

    /// The address without its path, such as `http://localhost:8080`.
    pub fn origin(&self) -> String {
        format!("{}://{}", self.scheme, self.authority)
    }

    pub fn is_https(&self) -> bool {
        self.scheme == Scheme::HTTPS
    }

    pub fn has_path(&self) -> bool {
        self.path != "/"
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}://{}{}", self.scheme, self.authority, self.path)
    }
}

impl FromStr for Target {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        const WRONG: &str = "must be an address such as http://localhost:8080/webhooks";

        if text.contains(['?', '#']) {
            return Err("must not contain ? or #");
        }
        let uri: Uri = text.parse().map_err(|_| WRONG)?;
        let path = uri.path().to_owned();
        let parts = uri.into_parts();
        let (Some(scheme), Some(authority)) = (parts.scheme, parts.authority) else {
            return Err(WRONG);
        };
        if scheme != Scheme::HTTP && scheme != Scheme::HTTPS {
            return Err("must start with http:// or https://");
        }
        // The HTTP client would ignore these two mistakes without a word.
        if authority.as_str().contains('@') {
            return Err("must not contain a user name or password");
        }
        let port = &authority.as_str()[authority.host().len()..];
        if !port.is_empty() && matches!(authority.port_u16(), None | Some(0)) {
            return Err("must have a port between 1 and 65535");
        }
        if authority.host().is_empty() {
            return Err(WRONG);
        }
        Ok(Self {
            scheme,
            authority,
            path,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn joined(forward: &str, path: &str) -> String {
        let target: Target = forward.parse().unwrap();
        target.join(path).unwrap().to_string()
    }

    #[test]
    fn adds_the_path_that_was_called() {
        for (forward, path, expected) in [
            // The examples in docs/system-design/02-architecture.md.
            (
                "http://localhost:8080/webhooks",
                "/stripe?a=1",
                "http://localhost:8080/webhooks/stripe?a=1",
            ),
            (
                "http://localhost:8080/webhooks",
                "/",
                "http://localhost:8080/webhooks",
            ),
            (
                "http://localhost:8080",
                "/hooks/github",
                "http://localhost:8080/hooks/github",
            ),
            ("http://a/w", "/?a=1", "http://a/w?a=1"),
            ("http://a/w/", "/", "http://a/w/"),
            ("http://a/w/", "/x/", "http://a/w/x/"),
            ("http://a", "/", "http://a/"),
            ("https://a:8443/w", "/x", "https://a:8443/w/x"),
            ("http://[::1]:80/w", "/x", "http://[::1]:80/w/x"),
            // Exactly as it came, even if it is unusual.
            (
                "http://a/w",
                "/a{b}/%7E;c?x='1'&&=",
                "http://a/w/a{b}/%7E;c?x='1'&&=",
            ),
        ] {
            assert_eq!(joined(forward, path), expected);
        }
    }

    #[test]
    fn a_path_cannot_change_the_host() {
        for path in [
            "//evil.com/x",
            "/@evil.com",
            "/:80@evil.com/",
            "/x?@evil.com",
        ] {
            let target: Target = "http://app:8080".parse().unwrap();
            let uri = target.join(path).unwrap();
            assert_eq!(uri.authority().unwrap(), "app:8080", "{path}");
            assert_eq!(uri.path_and_query().unwrap(), path);
        }
    }

    #[test]
    fn wrong_addresses_are_refused() {
        for wrong in [
            "",
            "localhost",
            "localhost:8080",
            "localhost:8080/webhooks",
            "/webhooks",
            "ftp://localhost/x",
            "http://",
            "http:///x",
            "http://:8080/x",
            "http://localhost:99999/x",
            "http://localhost:0/x",
            "http://localhost:/x",
            "http://local host/x",
            "http://me:secret@localhost/x",
            "http://localhost/x?a=1",
            "http://localhost/x#a",
        ] {
            assert!(wrong.parse::<Target>().is_err(), "{wrong:?}");
        }
    }
}
