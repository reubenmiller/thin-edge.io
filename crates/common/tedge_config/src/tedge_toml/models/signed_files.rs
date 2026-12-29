use crate::tedge_toml::AppendRemoveItem;
use serde::Deserialize;
use serde::Serialize;
use std::fmt::Display;
use std::str::FromStr;
use strum::IntoEnumIterator;
use tedge_signature::Purpose;

/// The kinds of files for which thin-edge.io can require a signature
#[derive(Clone, Copy, Debug, Eq, PartialEq, strum::Display, strum::EnumIter, strum::EnumString)]
#[strum(serialize_all = "lowercase")]
pub enum SignedFile {
    Software,
    Config,
    Firmware,
}

impl From<SignedFile> for Purpose {
    fn from(file: SignedFile) -> Self {
        match file {
            SignedFile::Software => Purpose::SOFTWARE,
            SignedFile::Config => Purpose::CONFIG,
            SignedFile::Firmware => Purpose::FIRMWARE,
        }
    }
}

/// A set of [SignedFile]
///
/// Any other name is an error, as nothing would be verified for it.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "ListOrText", into = "Vec<String>")]
pub struct SignedFiles(Vec<SignedFile>);

#[derive(Debug, thiserror::Error)]
#[error("Unknown kind of file '{0}': expected a comma-separated list of {expected}", expected = known_files())]
pub struct UnknownSignedFile(String);

fn known_files() -> String {
    let names: Vec<_> = SignedFile::iter().map(|f| format!("'{f}'")).collect();
    names.join(", ")
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ListOrText {
    List(Vec<String>),
    Text(String),
}

impl SignedFiles {
    pub fn purposes(&self) -> Vec<Purpose> {
        self.0.iter().copied().map(Purpose::from).collect()
    }

    fn from_names<'a>(names: impl Iterator<Item = &'a str>) -> Result<Self, UnknownSignedFile> {
        let mut files = Vec::new();
        for name in names.map(str::trim).filter(|name| !name.is_empty()) {
            let file = SignedFile::from_str(name).map_err(|_| UnknownSignedFile(name.into()))?;
            if !files.contains(&file) {
                files.push(file);
            }
        }
        Ok(SignedFiles(files))
    }
}

impl TryFrom<ListOrText> for SignedFiles {
    type Error = UnknownSignedFile;

    fn try_from(value: ListOrText) -> Result<Self, Self::Error> {
        match value {
            ListOrText::List(names) => Self::from_names(names.iter().map(String::as_str)),
            ListOrText::Text(names) => names.parse(),
        }
    }
}

impl FromStr for SignedFiles {
    type Err = UnknownSignedFile;

    fn from_str(names: &str) -> Result<Self, Self::Err> {
        Self::from_names(names.split(','))
    }
}

impl From<SignedFiles> for Vec<String> {
    fn from(files: SignedFiles) -> Self {
        files.0.iter().map(SignedFile::to_string).collect()
    }
}

impl Display for SignedFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", Vec::from(self.clone()))
    }
}

impl doku::Document for SignedFiles {
    fn ty() -> doku::Type {
        Vec::<String>::ty()
    }
}

impl AppendRemoveItem for SignedFiles {
    type Item = SignedFiles;

    fn append(current: Option<Self::Item>, new: Self::Item) -> Option<Self::Item> {
        let mut files = current.unwrap_or_default().0;
        for file in new.0 {
            if !files.contains(&file) {
                files.push(file);
            }
        }
        Some(SignedFiles(files))
    }

    fn remove(current: Option<Self::Item>, removed: Self::Item) -> Option<Self::Item> {
        let mut files = current?.0;
        files.retain(|file| !removed.0.contains(file));
        Some(SignedFiles(files))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    #[derive(Deserialize)]
    struct Settings {
        required: SignedFiles,
    }

    #[test_case(r#"required = ["software", "config"]"#; "list")]
    #[test_case(r#"required = "software, config""#; "text")]
    fn reads_the_kinds_of_files_from_toml(toml: &str) {
        let settings: Settings = toml::from_str(toml).unwrap();
        assert_eq!(
            settings.required.purposes(),
            [Purpose::SOFTWARE, Purpose::CONFIG]
        );
    }

    #[test_case(""; "empty text")]
    #[test_case(" , "; "empty names")]
    fn requires_no_signature_without_any_name(names: &str) {
        assert_eq!(
            names.parse::<SignedFiles>().unwrap(),
            SignedFiles::default()
        );
    }

    #[test]
    fn rejects_a_kind_of_file_which_would_not_be_verified() {
        assert!(toml::from_str::<Settings>(r#"required = ["configuration"]"#).is_err());
        let err = "software,configs".parse::<SignedFiles>().unwrap_err();
        assert_eq!(
            err.to_string(),
            "Unknown kind of file 'configs': expected a comma-separated list of 'software', 'config', 'firmware'"
        );
    }

    #[test]
    fn a_kind_of_file_can_be_added_and_removed() {
        let current = "software".parse().ok();
        let current = SignedFiles::append(current, "software,firmware".parse().unwrap());
        assert_eq!(current, "software,firmware".parse().ok());
        let current = SignedFiles::remove(current, "software".parse().unwrap());
        assert_eq!(current, "firmware".parse().ok());
    }
}
