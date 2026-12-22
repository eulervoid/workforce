//! Keys of policy text that this version of wf does not read. Setting a policy refuses them, as a
//! typo is likelier than a key of a newer version; a policy the log holds keeps them, so that an
//! older wf goes on beside a newer one, and they are named where the workforce is looked at.

use serde::de::{self, Deserializer, Visitor};

use super::{CheckConfig, ClaimsConfig, MergeConfig, Policy, RecoveryLevelConfig};
use super::{ReviewLevelConfig, TaskConfig, review_steps};

/// A key of policy text this version of wf does not read, such as `claim` for `claims`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownKey {
    /// Where it is, such as `lanes.default.claim` or `review[2].nmae`, counting from 0.
    path: String,
    /// The keys this version reads in the same table.
    known: &'static [&'static str],
}

impl UnknownKey {
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The key this version reads in the same table that is most like this one, if one is
    /// alike enough to be what was meant.
    pub fn closest(&self) -> Option<&'static str> {
        let name = self.path.rsplit('.').next().unwrap_or(&self.path);
        self.known
            .iter()
            .map(|known| (*known, strsim::jaro_winkler(name, known)))
            .filter(|(_, similarity)| *similarity >= 0.8)
            .max_by(|(_, left), (_, right)| left.total_cmp(right))
            .map(|(known, _)| known)
    }
}

impl std::fmt::Display for UnknownKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "`{}`", self.path)?;
        if let Some(closest) = self.closest() {
            return write!(formatter, "; did you mean `{closest}`?");
        }
        if self.known.is_empty() {
            return formatter.write_str(", in a table that has no keys yet");
        }
        let known: Vec<String> = self.known.iter().map(|key| format!("`{key}`")).collect();
        write!(formatter, "; known there are {}", known.join(", "))
    }
}

/// What a policy with `keys` is refused for: one key on the line, several below it.
pub(super) fn message(keys: &[UnknownKey]) -> String {
    match keys {
        [key] => format!("this version of wf does not know {key}"),
        keys => {
            let lines: Vec<String> = keys.iter().map(|key| format!("\n  {key}")).collect();
            format!(
                "this version of wf does not know these keys:{}",
                lines.concat()
            )
        }
    }
}

/// Deserializes `source` into `T`, with the keys it holds that `T` does not read.
pub(super) fn deserialize<T: de::DeserializeOwned>(
    source: &str,
) -> Result<(T, Vec<UnknownKey>), toml::de::Error> {
    let mut unknown = Vec::new();
    let value = serde_ignored::deserialize(toml::Deserializer::parse(source)?, |path| {
        let mut segments = Vec::new();
        collect(&path, &mut segments);
        let table: Vec<&str> = segments[..segments.len().saturating_sub(1)]
            .iter()
            .filter_map(|segment| match segment {
                Segment::Key(key) => Some(key.as_str()),
                Segment::Index(_) => None,
            })
            .collect();
        unknown.push(UnknownKey {
            path: render(&segments),
            known: known_keys(&table),
        });
    })?;
    Ok((value, unknown))
}

enum Segment {
    Key(String),
    Index(usize),
}

fn collect(path: &serde_ignored::Path, segments: &mut Vec<Segment>) {
    match path {
        serde_ignored::Path::Root => {}
        serde_ignored::Path::Seq { parent, index } => {
            collect(parent, segments);
            segments.push(Segment::Index(*index));
        }
        serde_ignored::Path::Map { parent, key } => {
            collect(parent, segments);
            segments.push(Segment::Key(key.clone()));
        }
        serde_ignored::Path::Some { parent }
        | serde_ignored::Path::NewtypeStruct { parent }
        | serde_ignored::Path::NewtypeVariant { parent } => collect(parent, segments),
    }
}

fn render(segments: &[Segment]) -> String {
    let mut rendered = String::new();
    for segment in segments {
        match segment {
            Segment::Key(key) if rendered.is_empty() => rendered.push_str(key),
            Segment::Key(key) => {
                rendered.push('.');
                rendered.push_str(key);
            }
            Segment::Index(index) => rendered.push_str(&format!("[{index}]")),
        }
    }
    rendered
}

/// The keys this version reads in the table at `table`, its keys without the positions in
/// arrays.
fn known_keys(table: &[&str]) -> &'static [&'static str] {
    match table {
        [] => fields_of::<Policy>(),
        ["tasks"] => fields_of::<TaskConfig>(),
        ["merge"] => fields_of::<MergeConfig>(),
        ["merge", "check"] => fields_of::<CheckConfig>(),
        ["claims"] => fields_of::<ClaimsConfig>(),
        ["review"] => fields_of::<ReviewLevelConfig>(),
        ["review", "steps"] => review_steps::agent_step_keys(),
        // The `agent` of a recovery step needs none: `toml` refuses the keys of an enum variant
        // it does not know itself, naming the known ones.
        ["recovery"] => fields_of::<RecoveryLevelConfig>(),
        // A lane has no keys yet, and a table wf does not read has none it knows.
        _ => &[],
    }
}

/// The keys of a table `T` is read from: serde's derive hands them to the deserializer.
pub(super) fn fields_of<T: de::DeserializeOwned>() -> &'static [&'static str] {
    let mut fields: &'static [&'static str] = &[];
    let _ = T::deserialize(FieldsOf(&mut fields));
    fields
}

/// A deserializer that only notes the fields of the struct asked of it, then fails.
struct FieldsOf<'a>(&'a mut &'static [&'static str]);

impl<'de> Deserializer<'de> for FieldsOf<'_> {
    type Error = de::value::Error;

    fn deserialize_any<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value, Self::Error> {
        Err(de::Error::custom("only the fields of a struct are noted"))
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        _visitor: V,
    ) -> Result<V::Value, Self::Error> {
        *self.0 = fields;
        Err(de::Error::custom("only the fields of a struct are noted"))
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf
        option unit unit_struct newtype_struct seq tuple tuple_struct map enum identifier
        ignored_any
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_keys_of_a_table_are_those_serde_reads() {
        assert_eq!(
            fields_of::<TaskConfig>(),
            &["lane", "review", "recovery"][..]
        );
        assert!(fields_of::<MergeConfig>().contains(&"check"));
        assert!(review_steps::agent_step_keys().contains(&"instructions"));
    }

    #[test]
    fn a_key_is_paired_with_the_closest_known_one_only_if_it_is_alike() {
        let key = |path: &str| UnknownKey {
            path: path.to_string(),
            known: fields_of::<Policy>(),
        };
        assert_eq!(key("claim").closest(), Some("claims"));
        assert_eq!(key("reviews").closest(), Some("review"));
        assert_eq!(key("assignment").closest(), None);
        assert!(key("assignment").to_string().contains("`lanes`"));
    }
}
