//! Parse `commons_get_coinbase_outputs` for GBT.
//!
//! Shared by NodeAPI and `MiningRpc` so hold / script rules cannot drift.

use crate::module::traits::ModuleError;
use serde_json::Value;

/// Parse `commons_get_coinbase_outputs`. `None` = do not use Commons.
/// Holding is an error so GBT does not issue a node-default coinbase.
pub fn commons_gbt_outputs(v: &Value) -> Result<Option<Vec<(i64, Vec<u8>)>>, ModuleError> {
    if v.get("issue_work").and_then(|x| x.as_bool()) == Some(false) {
        return Err(ModuleError::OperationError(
            "commons pool holding; not issuing work".into(),
        ));
    }
    let Some(arr) = v.get("outputs").and_then(|x| x.as_array()) else {
        return Ok(None);
    };
    if arr.is_empty() {
        return Ok(None);
    }
    let mut outs = Vec::with_capacity(arr.len());
    for o in arr {
        let raw = o
            .get("value_sats")
            .or_else(|| o.get("value"))
            .ok_or_else(|| ModuleError::OperationError("commons output missing value".into()))?;
        let value = if let Some(n) = raw.as_i64() {
            n
        } else if raw.as_u64().is_some() {
            return Err(ModuleError::OperationError(
                "commons output value is outside the money range".into(),
            ));
        } else {
            return Err(ModuleError::OperationError(
                "commons output missing value".into(),
            ));
        };
        if !(0..=blvm_protocol::constants::MAX_MONEY).contains(&value) {
            return Err(ModuleError::OperationError(
                "commons output value is outside the money range".into(),
            ));
        }
        let script = hex::decode(
            o.get("script")
                .or_else(|| o.get("script_pubkey"))
                .and_then(|x| x.as_str())
                .ok_or_else(|| {
                    ModuleError::OperationError("commons output missing script".into())
                })?,
        )
        .map_err(|e| ModuleError::OperationError(format!("commons script: {e}")))?;
        outs.push((value, script));
    }
    Ok(Some(outs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commons_outputs_reject_negative_and_overflow_values() {
        let negative = serde_json::json!({
            "issue_work": true,
            "outputs": [{"script": "51", "value_sats": -1}]
        });
        assert!(commons_gbt_outputs(&negative).is_err());

        let overflow = serde_json::json!({
            "issue_work": true,
            "outputs": [{"script": "51", "value_sats": u64::MAX}]
        });
        assert!(commons_gbt_outputs(&overflow).is_err());

        let zero = serde_json::json!({
            "issue_work": true,
            "outputs": [{"script": "51", "value_sats": 0}]
        });
        let outs = commons_gbt_outputs(&zero).unwrap().unwrap();
        assert_eq!(outs[0].0, 0);

        let ok = serde_json::json!({
            "issue_work": true,
            "outputs": [{"script": "51", "value_sats": 50_000}]
        });
        let outs = commons_gbt_outputs(&ok).unwrap().unwrap();
        assert_eq!(outs[0].0, 50_000);
    }
}
