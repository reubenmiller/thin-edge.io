use std::borrow::Cow;
use std::fmt::Display;
use std::str::FromStr;

/// What a file is used for, such as `software` or `config`
///
/// A key is only trusted for some purposes, and a signature is only valid for one.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Purpose(Cow<'static, str>);

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("Invalid purpose '{0}': expected up to 64 lowercase letters, digits and dashes, starting with a letter")]
pub struct InvalidPurpose(String);

impl Purpose {
    pub const SOFTWARE: Purpose = Purpose(Cow::Borrowed("software"));
    pub const CONFIG: Purpose = Purpose(Cow::Borrowed("config"));
    pub const FIRMWARE: Purpose = Purpose(Cow::Borrowed("firmware"));

    /// The namespace given to `ssh-keygen -n` to sign a file for this purpose
    ///
    /// The prefix keeps these signatures apart from the ones made for something else than a file.
    pub fn namespace(&self) -> String {
        format!("tedge-{self}")
    }
}

impl Display for Purpose {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for Purpose {
    type Err = InvalidPurpose;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        let valid = name.len() <= 64
            && name.starts_with(|c: char| c.is_ascii_lowercase())
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if valid {
            Ok(Purpose(Cow::Owned(name.to_owned())))
        } else {
            Err(InvalidPurpose(name.to_owned()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    #[test]
    fn the_name_of_a_purpose_is_the_end_of_its_namespace() {
        let purpose: Purpose = "my-plugin2".parse().unwrap();
        assert_eq!(purpose.namespace(), "tedge-my-plugin2");
    }

    #[test_case(""; "empty")]
    #[test_case("-n"; "option of a command")]
    #[test_case("Config"; "uppercase")]
    #[test_case("config,software"; "list of namespaces")]
    #[test_case("*"; "pattern")]
    fn rejects_a_name_with_another_meaning_for_openssh(name: &str) {
        assert!(name.parse::<Purpose>().is_err());
    }
}
