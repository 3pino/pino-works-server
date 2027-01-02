//! The conditions a `PUT` of a file of the shared folder was sent under (`If-Match`, `If-None-Match`).
//! dav-server looks at them before it takes the body, which can take minutes, so they are looked at again when
//! the new content takes the place of the file.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::header::{IF_MATCH, IF_NONE_MATCH};
use axum::http::{HeaderMap, HeaderName};
use dav_server::fs::DavMetaData;

use super::fs::Meta;

#[derive(Debug)]
pub struct Conditions {
    headers: HeaderMap,
    refused: AtomicBool,
}

impl Conditions {
    /// None for a request which has no condition.
    pub fn of(request: &HeaderMap) -> Option<Self> {
        let mut headers = HeaderMap::new();
        for name in [IF_MATCH, IF_NONE_MATCH] {
            for value in request.get_all(&name) {
                headers.append(name.clone(), value.clone());
            }
        }
        (!headers.is_empty()).then(|| Conditions {
            headers,
            refused: AtomicBool::new(false),
        })
    }

    /// Whether the write may still take the place of what is at `target`. A refusal is kept for the answer.
    pub fn check(&self, target: &Path) -> io::Result<bool> {
        let tag = match std::fs::symlink_metadata(target) {
            Ok(meta) => Meta::of_std(&meta).etag(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let holds = self.holds(tag.as_deref());
        if !holds {
            self.refuse();
        }
        Ok(holds)
    }

    pub fn refuse(&self) {
        self.refused.store(true, Ordering::Relaxed);
    }

    pub fn refused(&self) -> bool {
        self.refused.load(Ordering::Relaxed)
    }

    /// `tag` is the entity tag of the file, None without a file.
    fn holds(&self, tag: Option<&str>) -> bool {
        (!self.headers.contains_key(IF_MATCH) || tag.is_some_and(|t| self.names(&IF_MATCH, t)))
            && !tag.is_some_and(|t| self.names(&IF_NONE_MATCH, t))
    }

    /// Whether the header names the file with this tag. `*` names any file. A weak tag names none, as in
    /// dav-server's own check.
    fn names(&self, header: &HeaderName, tag: &str) -> bool {
        let quoted = format!("\"{tag}\"");
        self.headers
            .get_all(header)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|value| value.trim() == "*" || value.split(',').any(|t| t.trim() == quoted))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conditions(headers: &[(HeaderName, &str)]) -> Conditions {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.append(name.clone(), value.parse().unwrap());
        }
        Conditions::of(&map).unwrap()
    }

    #[test]
    fn if_match_needs_the_file_it_names() {
        let one = conditions(&[(IF_MATCH, "\"a\", \"b\"")]);
        assert!(one.holds(Some("b")));
        assert!(!one.holds(Some("c")));
        assert!(!one.holds(None));
        let any = conditions(&[(IF_MATCH, "*")]);
        assert!(any.holds(Some("c")));
        assert!(!any.holds(None));
        assert!(!conditions(&[(IF_MATCH, "W/\"a\"")]).holds(Some("a")));
    }

    #[test]
    fn if_none_match_needs_the_file_to_be_another_one_or_absent() {
        let new = conditions(&[(IF_NONE_MATCH, "*")]);
        assert!(new.holds(None));
        assert!(!new.holds(Some("a")));
        let other = conditions(&[(IF_NONE_MATCH, "\"a\"")]);
        assert!(other.holds(Some("b")));
        assert!(!other.holds(Some("a")));
    }

    #[test]
    fn a_request_without_a_condition_has_none() {
        assert!(Conditions::of(&HeaderMap::new()).is_none());
    }
}
