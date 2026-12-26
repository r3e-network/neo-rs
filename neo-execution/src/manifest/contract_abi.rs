//! ContractAbi - matches C# Neo.SmartContract.Manifest.ContractAbi exactly

use crate::error::CoreError;
use crate::manifest::stack_value_helpers::{decode_stack_value_objects, required_struct_fields};
use crate::manifest::{ContractEventDescriptor, ContractMethodDescriptor};
use neo_primitives::ContractParameterType;
use neo_vm::Interoperable;
use neo_vm::StackItem;
use neo_vm::StackValue;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

/// Represents the ABI of a smart contract (matches C# ContractAbi)
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ContractAbi {
    /// The methods in the ABI
    pub methods: Vec<ContractMethodDescriptor>,

    /// The events in the ABI
    pub events: Vec<ContractEventDescriptor>,

    #[serde(skip)]
    method_dictionary: Option<HashMap<(String, i32), usize>>,
}

// Hashing skips `method_dictionary`: it is a memoization cache derived from
// `methods`, and std `HashMap` itself is not `Hash`. The remaining fields
// fully determine the ABI's identity.
impl Hash for ContractAbi {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.methods.hash(state);
        self.events.hash(state);
    }
}

impl ContractAbi {
    /// Creates a new ContractAbi
    pub fn new(
        methods: Vec<ContractMethodDescriptor>,
        events: Vec<ContractEventDescriptor>,
    ) -> Self {
        Self {
            methods,
            events,
            method_dictionary: None,
        }
    }

    /// Gets the method with the specified name
    pub fn get_method(&mut self, name: &str, pcount: i32) -> Option<&ContractMethodDescriptor> {
        // Build dictionary if not already built
        if self.method_dictionary.is_none() {
            let mut dict = HashMap::new();
            for (i, method) in self.methods.iter().enumerate() {
                dict.insert((method.name.clone(), method.parameters.len() as i32), i);
                dict.entry((method.name.clone(), -1)).or_insert(i);
            }
            self.method_dictionary = Some(dict);
        }

        // Look up method
        if let Some(dict) = &self.method_dictionary
            && let Some(&index) = dict.get(&(name.to_string(), pcount))
        {
            return self.methods.get(index);
        }

        None
    }

    /// Returns whether the ABI declares a method matching `name` and `pcount` (`-1` for any arity)
    /// without cloning or mutating the ABI descriptor table.
    pub fn has_method(&self, name: &str, pcount: i32) -> bool {
        self.methods.iter().any(|method| {
            method.name == name && (pcount == -1 || method.parameters.len() as i32 == pcount)
        })
    }

    /// Gets the method with the specified name and optional arity (`-1` matches the
    /// first overload with `name`, matching [`Self::get_method`]) without mutating the ABI cache.
    pub fn get_method_by_arity(
        &self,
        name: &str,
        pcount: i32,
    ) -> Option<&ContractMethodDescriptor> {
        if pcount == -1 {
            self.methods.iter().find(|method| method.name == name)
        } else {
            self.methods
                .iter()
                .rev()
                .find(|method| method.name == name && method.parameters.len() as i32 == pcount)
        }
    }

    /// Gets the method with the specified name and parameter count without modifying the ABI cache.
    pub fn get_method_ref(
        &self,
        name: &str,
        parameter_count: usize,
    ) -> Option<&ContractMethodDescriptor> {
        self.methods.iter().find(|method| {
            if method.name != name {
                return false;
            }

            if parameter_count == method.parameters.len() {
                return true;
            }

            if parameter_count == 0 && method.parameters.is_empty() {
                return true;
            }

            false
        })
    }

    /// Creates from JSON
    pub fn from_json(json: &serde_json::Value) -> Result<Self, String> {
        let obj = json.as_object().ok_or("Expected object")?;

        let methods: Vec<ContractMethodDescriptor> = match obj.get("methods") {
            None | Some(serde_json::Value::Null) => Vec::new(),
            Some(serde_json::Value::Array(arr)) => arr
                .iter()
                .map(ContractMethodDescriptor::from_json)
                .collect::<Result<Vec<_>, _>>()?,
            Some(_) => return Err("Expected methods array".to_string()),
        };

        let events: Vec<ContractEventDescriptor> = match obj.get("events") {
            None | Some(serde_json::Value::Null) => Vec::new(),
            Some(serde_json::Value::Array(arr)) => arr
                .iter()
                .map(ContractEventDescriptor::from_json)
                .collect::<Result<Vec<_>, _>>()?,
            Some(_) => return Err("Expected events array".to_string()),
        };

        if methods.is_empty() {
            return Err("ABI must have at least one method".to_string());
        }

        Ok(Self::new(methods, events))
    }

    /// Converts to JSON
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "methods": self.methods.iter().map(super::contract_method_descriptor::ContractMethodDescriptor::to_json).collect::<Vec<_>>(),
            "events": self.events.iter().map(super::contract_event_descriptor::ContractEventDescriptor::to_json).collect::<Vec<_>>(),
        })
    }

    /// Approximate serialized size of the ABI.
    pub fn size(&self) -> usize {
        let methods_size: usize = self
            .methods
            .iter()
            .map(super::contract_method_descriptor::ContractMethodDescriptor::size)
            .sum();
        let events_size: usize = self
            .events
            .iter()
            .map(super::contract_event_descriptor::ContractEventDescriptor::size)
            .sum();
        methods_size + events_size
    }

    /// Converts to a neo-vm-rs stack value (matches C# `ContractAbi.ToStackItem` layout).
    pub fn to_stack_value(&self) -> StackValue {
        StackValue::Struct(vec![
            StackValue::Array(
                self.methods
                    .iter()
                    .map(ContractMethodDescriptor::to_stack_value)
                    .collect(),
            ),
            StackValue::Array(
                self.events
                    .iter()
                    .map(ContractEventDescriptor::to_stack_value)
                    .collect(),
            ),
        ])
    }

    /// Updates this ABI from a neo-vm-rs stack value.
    pub fn from_stack_value(&mut self, stack_value: StackValue) -> Result<(), CoreError> {
        let items = required_struct_fields(stack_value, "ContractAbi", 2)?;

        let methods = decode_stack_value_objects(
            items[0].clone(),
            ContractMethodDescriptor::from_stack_value,
        )?;
        let events = decode_stack_value_objects(
            items[1].clone(),
            ContractEventDescriptor::from_stack_value,
        )?;

        if let Some(methods) = methods {
            self.methods = methods;
        }
        if let Some(events) = events {
            self.events = events;
        }
        self.method_dictionary = None;

        Ok(())
    }

    /// Validates the ABI structure.
    pub fn validate(&self) -> Result<(), String> {
        if self.methods.is_empty() {
            return Err("ABI must contain at least one method".to_string());
        }
        for method in &self.methods {
            if method.name.is_empty() {
                return Err("Method name cannot be empty".to_string());
            }
            let mut param_names = HashSet::with_capacity(method.parameters.len());
            for param in &method.parameters {
                if param.name.is_empty() {
                    return Err("Parameter name cannot be empty".to_string());
                }
                if param.param_type == ContractParameterType::Void {
                    return Err("Parameter type cannot be Void".to_string());
                }
                if !param_names.insert(param.name.as_str()) {
                    return Err(format!("Duplicate parameter name '{}'", param.name));
                }
            }
        }
        for event in &self.events {
            if event.name.is_empty() {
                return Err("Event name cannot be empty".to_string());
            }
            let mut param_names = HashSet::with_capacity(event.parameters.len());
            for param in &event.parameters {
                if param.name.is_empty() {
                    return Err("Parameter name cannot be empty".to_string());
                }
                if param.param_type == ContractParameterType::Void {
                    return Err("Parameter type cannot be Void".to_string());
                }
                if !param_names.insert(param.name.as_str()) {
                    return Err(format!("Duplicate event parameter name '{}'", param.name));
                }
            }
        }
        Ok(())
    }
}

impl_interoperable!(
    ContractAbi,
    "Failed to convert ContractAbi StackItem to StackValue: {error}",
    "Failed to convert ContractAbi StackValue to StackItem: {error}"
);

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::ContractParameterType;
    use neo_vm::StackValue;

    fn method(name: &str) -> ContractMethodDescriptor {
        ContractMethodDescriptor::new(
            name.to_string(),
            Vec::new(),
            ContractParameterType::Void,
            7,
            true,
        )
        .unwrap()
    }

    fn event(name: &str) -> ContractEventDescriptor {
        ContractEventDescriptor::new(name.to_string(), Vec::new()).unwrap()
    }

    #[test]
    fn get_method_wildcard_returns_first_overload() {
        let param = crate::manifest::ContractParameterDefinition::new(
            "account".to_string(),
            ContractParameterType::Hash160,
        )
        .unwrap();
        let first = ContractMethodDescriptor::new(
            "verify".to_string(),
            Vec::new(),
            ContractParameterType::Boolean,
            7,
            true,
        )
        .unwrap();
        let second = ContractMethodDescriptor::new(
            "verify".to_string(),
            vec![param],
            ContractParameterType::Boolean,
            19,
            true,
        )
        .unwrap();
        let mut abi = ContractAbi::new(vec![first, second], Vec::new());

        let resolved = abi
            .get_method("verify", -1)
            .expect("wildcard get_method must resolve verify");
        assert_eq!(resolved.offset, 7);
        assert!(resolved.parameters.is_empty());
    }

    #[test]
    fn contract_abi_projects_to_neo_vm_rs_stack_value() {
        let abi = ContractAbi::new(vec![method("main")], vec![event("Notify")]);

        assert_eq!(
            abi.to_stack_value(),
            StackValue::Struct(vec![
                StackValue::Array(vec![StackValue::Struct(vec![
                    StackValue::ByteString(b"main".to_vec()),
                    StackValue::Array(Vec::new()),
                    StackValue::Integer(ContractParameterType::Void as u8 as i64),
                    StackValue::Integer(7),
                    StackValue::Boolean(true),
                ])]),
                StackValue::Array(vec![StackValue::Struct(vec![
                    StackValue::ByteString(b"Notify".to_vec()),
                    StackValue::Array(Vec::new()),
                ])]),
            ])
        );
    }

    #[test]
    fn contract_abi_stack_item_projection_matches_stack_value_projection() {
        let abi = ContractAbi::new(vec![method("transfer")], Vec::new());
        let expected = StackItem::try_from(abi.to_stack_value()).unwrap();

        assert_eq!(abi.to_stack_item().unwrap(), expected);
    }

    #[test]
    fn contract_abi_reads_from_neo_vm_rs_stack_value_and_clears_method_cache() {
        let mut abi = ContractAbi::new(vec![method("old")], Vec::new());
        assert!(abi.get_method("old", 0).is_some());

        abi.from_stack_value(StackValue::Struct(vec![
            StackValue::Array(vec![method("new").to_stack_value()]),
            StackValue::Array(vec![event("Updated").to_stack_value()]),
        ]))
        .unwrap();

        assert!(abi.get_method("old", 0).is_none());
        assert!(abi.get_method("new", 0).is_some());
        assert_eq!(abi.events, vec![event("Updated")]);
    }

    #[test]
    fn contract_abi_reads_struct_sequences_from_neo_vm_rs_stack_value() {
        let mut abi = ContractAbi::default();

        abi.from_stack_value(StackValue::Struct(vec![
            StackValue::Struct(vec![method("main").to_stack_value()]),
            StackValue::Struct(vec![event("Notify").to_stack_value()]),
        ]))
        .unwrap();

        assert_eq!(abi.methods, vec![method("main")]);
        assert_eq!(abi.events, vec![event("Notify")]);
    }
}
