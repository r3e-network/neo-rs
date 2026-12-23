use crate::error::CoreError;
use crate::manifest::ContractParameterDefinition;
use neo_vm::StackValue;

pub(super) fn required_struct_fields(
    stack_value: StackValue,
    type_name: &str,
    required_len: usize,
) -> Result<Vec<StackValue>, CoreError> {
    let StackValue::Struct(items) = stack_value else {
        return Err(CoreError::invalid_format(format!(
            "{type_name} expects Struct stack value"
        )));
    };

    if items.len() < required_len {
        return Err(CoreError::invalid_format(format!(
            "{type_name} stack value must contain {required_len} elements, found {}",
            items.len()
        )));
    }

    Ok(items)
}

pub(super) fn decode_stack_value_objects<T>(
    stack_value: StackValue,
    mut update: impl FnMut(&mut T, StackValue) -> Result<(), CoreError>,
) -> Result<Option<Vec<T>>, CoreError>
where
    T: Default,
{
    let (StackValue::Array(items) | StackValue::Struct(items)) = stack_value else {
        return Ok(None);
    };

    items
        .into_iter()
        .map(|item| {
            let mut decoded = T::default();
            update(&mut decoded, item)?;
            Ok(decoded)
        })
        .collect::<Result<Vec<_>, CoreError>>()
        .map(Some)
}

/// Parses the `name` and `parameters` fields shared by the event and method
/// descriptor JSON layouts (`v3.11.6`: `parameters` is required and invalid
/// elements fail parsing instead of being silently dropped).
pub(super) fn parse_name_and_parameters(
    obj: &serde_json::Map<String, serde_json::Value>,
) -> Result<(String, Vec<ContractParameterDefinition>), String> {
    let name = obj
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or("Missing name")?
        .to_string();
    let arr = obj
        .get("parameters")
        .and_then(|v| v.as_array())
        .ok_or("Missing parameters")?;
    let mut parameters = Vec::with_capacity(arr.len());
    for p in arr {
        parameters.push(ContractParameterDefinition::from_json(p)?);
    }
    Ok((name, parameters))
}

/// Stack items for the name and parameter list that both descriptor
/// `to_stack_value` layouts lead with.
pub(super) fn name_and_parameters_stack_items(
    name: &str,
    parameters: &[ContractParameterDefinition],
) -> Vec<StackValue> {
    vec![
        StackValue::ByteString(name.as_bytes().to_vec()),
        StackValue::Array(
            parameters
                .iter()
                .map(ContractParameterDefinition::to_stack_value)
                .collect(),
        ),
    ]
}

/// Decodes the `name` and `parameters` stack fields that both descriptor
/// `from_stack_value` layouts lead with. A field that is absent or does not
/// decode keeps the descriptor's current value.
pub(super) fn update_name_and_parameters(
    items: &[StackValue],
    name: &mut String,
    parameters: &mut Vec<ContractParameterDefinition>,
) -> Result<(), CoreError> {
    if let Some(bytes) = items[0].to_byte_string_bytes()
        && let Ok(decoded) = String::from_utf8(bytes)
    {
        *name = decoded;
    }

    if let Some(decoded) = decode_stack_value_objects(
        items[1].clone(),
        ContractParameterDefinition::from_stack_value,
    )? {
        *parameters = decoded;
    }

    Ok(())
}
