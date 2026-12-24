//! The names of the fields a type reads.
//!
//! Asked of the type and not of a value: a field that is left out while it is
//! empty is in no value to look at.

use serde::{
    Deserialize, Deserializer,
    de::{Error, Visitor, value},
    forward_to_deserialize_any,
};

/// Every field `T` has, as it is spelled in a document. None for what is no struct.
pub(crate) fn of<'de, T: Deserialize<'de>>() -> &'static [&'static str] {
    let mut names: &'static [&'static str] = &[];
    // It answers with an error always: the names are all that was wanted.
    let _ = T::deserialize(Asked(&mut names));
    names
}

struct Asked<'a>(&'a mut &'static [&'static str]);

impl<'de> Deserializer<'de> for Asked<'_> {
    type Error = value::Error;

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        fields: &'static [&'static str],
        _: V,
    ) -> Result<V::Value, Self::Error> {
        *self.0 = fields;
        Err(value::Error::custom("only the names were asked for"))
    }

    fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
        Err(value::Error::custom("this is not a struct"))
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map enum identifier ignored_any
    }
}

#[cfg(test)]
mod tests {
    use velstra_cloud_model::resources::VolumeSpec;

    #[test]
    fn a_field_that_is_left_out_while_empty_is_named_too() {
        let names = super::of::<VolumeSpec>();
        assert!(names.contains(&"size_gib"));
        assert!(names.contains(&"source_backup"));
        assert!(super::of::<String>().is_empty());
    }
}
