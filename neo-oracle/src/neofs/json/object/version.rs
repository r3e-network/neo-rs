use super::super::super::proto::neofs_v2;
use super::super::helpers::{finish_json, push_json_field};

pub(crate) fn neofs_json_version(version: &neofs_v2::refs::Version) -> String {
    let mut out = String::from("{ ");
    let mut first = true;

    if version.major != 0 {
        push_json_field(&mut out, &mut first, "major", &version.major.to_string());
    }
    if version.minor != 0 {
        push_json_field(&mut out, &mut first, "minor", &version.minor.to_string());
    }

    finish_json(&mut out, first);
    out
}
