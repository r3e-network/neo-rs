use super::JToken;
use crate::j_array::JArray;
use crate::j_object::JObject;

impl From<bool> for JToken {
    fn from(value: bool) -> Self {
        Self::Boolean(value)
    }
}

impl From<f64> for JToken {
    fn from(value: f64) -> Self {
        Self::Number(value)
    }
}

impl From<String> for JToken {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<&str> for JToken {
    fn from(value: &str) -> Self {
        Self::String(value.to_string())
    }
}

impl From<JArray> for JToken {
    fn from(value: JArray) -> Self {
        Self::Array(value)
    }
}
impl From<JObject> for JToken {
    fn from(value: JObject) -> Self {
        Self::Object(value)
    }
}

impl From<Vec<Option<Self>>> for JToken {
    fn from(value: Vec<Option<Self>>) -> Self {
        Self::Array(JArray::from_vec(value))
    }
}
