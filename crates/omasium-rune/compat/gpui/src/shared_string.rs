use std::borrow::{Borrow, Cow};
use std::fmt;
use std::ops::Deref;
use std::sync::Arc;

#[derive(Clone, Eq, PartialOrd, Ord)]
pub enum SharedString {
    Static(&'static str),
    Shared(Arc<str>),
}
impl SharedString {
    pub const fn new_static(s: &'static str) -> Self {
        Self::Static(s)
    }
    pub fn new(s: impl AsRef<str>) -> Self {
        Self::Shared(s.as_ref().into())
    }
    pub fn as_str(&self) -> &str {
        match self {
            Self::Static(s) => s,
            Self::Shared(s) => s,
        }
    }
}
impl Default for SharedString {
    fn default() -> Self {
        Self::Static("")
    }
}
impl Deref for SharedString {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}
impl AsRef<str> for SharedString {
    fn as_ref(&self) -> &str {
        self
    }
}
impl Borrow<str> for SharedString {
    fn borrow(&self) -> &str {
        self
    }
}
impl std::hash::Hash for SharedString {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}
impl PartialEq for SharedString {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}
impl PartialEq<str> for SharedString {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}
impl PartialEq<&str> for SharedString {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}
impl PartialEq<String> for SharedString {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other
    }
}
impl PartialEq<SharedString> for String {
    fn eq(&self, other: &SharedString) -> bool {
        other.as_str() == self
    }
}
impl fmt::Debug for SharedString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_str().fmt(f)
    }
}
impl fmt::Display for SharedString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self)
    }
}
impl From<&'static str> for SharedString {
    fn from(s: &'static str) -> Self {
        Self::Static(s)
    }
}
impl From<String> for SharedString {
    fn from(s: String) -> Self {
        Self::Shared(s.into())
    }
}
impl From<&String> for SharedString {
    fn from(s: &String) -> Self {
        Self::Shared(s.as_str().into())
    }
}
impl From<Arc<str>> for SharedString {
    fn from(s: Arc<str>) -> Self {
        Self::Shared(s)
    }
}
impl From<Cow<'static, str>> for SharedString {
    fn from(s: Cow<'static, str>) -> Self {
        match s {
            Cow::Borrowed(s) => Self::Static(s),
            Cow::Owned(s) => s.into(),
        }
    }
}
impl From<SharedString> for String {
    fn from(s: SharedString) -> Self {
        s.as_str().to_owned()
    }
}
