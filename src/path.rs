//! Rules about the paths that webhooks arrive on.

use percent_encoding::percent_decode_str;

/// A path must not be able to climb out of the folder given in `--forward`.
/// See docs/system-design/06-security.md.
pub fn is_safe(path: &str) -> bool {
    path.starts_with('/') && path.split('/').all(is_safe_part)
}

/// Whether `path` is `folder` or something in it. `/a/b` is under `/a`, but `/ab`
/// is not.
pub fn is_under(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder.trim_end_matches('/'))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn is_safe_part(part: &str) -> bool {
    let part: Vec<u8> = percent_decode_str(part).collect();
    // Some Java servers read "..;x" as "..".
    let name = part.split(|&b| b == b';').next().unwrap_or_default();

    name != b"." && name != b".." && !part.contains(&b'/') && !part.contains(&b'\\')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_paths_are_safe() {
        for path in [
            "/",
            "/stripe",
            "/hooks/github/",
            "/a.b/..c/...",
            "/v1;x=1/hook",
            "/caf%C3%A9",
            "/with%20space",
            "//double",
        ] {
            assert!(is_safe(path), "{path}");
        }
    }

    #[test]
    fn paths_that_could_escape_are_not() {
        for path in [
            "/..",
            "/../admin",
            "/a/../../admin",
            "/./x",
            "/%2e%2e/admin",
            "/%2E./admin",
            "/..;/admin",
            "/..;a=b/admin",
            "/%2e%2e%3b/admin",
            "/..%2fadmin",
            "/a%2Fb",
            "/..%5cadmin",
            "/a\\b",
            "no-slash",
            "",
        ] {
            assert!(!is_safe(path), "{path}");
        }
    }

    #[test]
    fn a_folder_contains_itself_and_what_is_below() {
        for (path, folder, expected) in [
            ("/stripe", "/stripe", true),
            ("/stripe/", "/stripe", true),
            ("/stripe/refunds", "/stripe", true),
            ("/stripe/refunds", "/stripe/", true),
            ("/stripe", "/stripe/", true),
            ("/stripe-test", "/stripe", false),
            ("/a/stripe", "/stripe", false),
            ("/Stripe", "/stripe", false),
            ("/", "/stripe", false),
            ("/", "/", true),
            ("/anything", "/", true),
        ] {
            assert_eq!(is_under(path, folder), expected, "{path} under {folder}");
        }
    }
}
