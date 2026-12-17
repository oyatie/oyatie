use crate::{FdbConfig, FdbStore};
use mail_kernel::Error;
use serde_json::Value;
use std::collections::BTreeSet;

fn admitted(status: &Value) -> bool {
    let cluster = &status["cluster"];
    let config = &cluster["configuration"];
    if config["redundancy_mode"] != "three_datacenter"
        || status["client"]["database_status"]["available"] != true
    {
        return false;
    }
    let Some(processes) = cluster["processes"].as_object() else {
        return false;
    };
    let active: BTreeSet<_> = processes
        .values()
        .filter(|p| p["excluded"] != true)
        .filter_map(|p| p["locality"]["dcid"].as_str())
        .filter(|dc| !dc.is_empty())
        .collect();
    active.len() >= 2
}

impl FdbStore {
    #[cfg(feature = "fdb")]
    fn cluster_status(&self) -> Result<Value, Error> {
        let tx = self
            .database()
            .create_transaction()
            .map_err(|_| Error::Unavailable)?;
        // The status module gathers reports from multiple processes and can
        // take longer than the ordinary transaction timeout during recovery.
        tx.timeout_millis(15_000).map_err(|_| Error::Unavailable)?;
        let status = tx
            .get(b"\xff\xff/status/json", false)
            .block()
            .and_then(|ready| ready.value())
            .map_err(|_| Error::Unavailable)?
            .ok_or(Error::Unavailable)?;
        crate::transaction::decode(&status)
    }
    #[cfg(not(feature = "fdb"))]
    fn cluster_status(&self) -> Result<Value, Error> {
        Err(Error::Unavailable)
    }

    /// Only the regional topology is admitted for distributed listeners. A
    /// recovering cluster may have a data center temporarily offline.
    pub fn open_regional(config: FdbConfig) -> Result<Self, Error> {
        let store = Self::open(config)?;
        let status = store.cluster_status()?;
        if !admitted(&status) {
            return Err(Error::Unavailable);
        }
        Ok(store)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn admission_refuses_single_or_ambiguous_domains() {
        let mut status = json!({"client":{"database_status":{"available":true}},
            "cluster":{"configuration":{"redundancy_mode":"three_datacenter"},
            "processes":{"a":{"locality":{"dcid":"east"}},"b":{"locality":{"dcid":"west"}}}}});
        assert!(admitted(&status));
        status["cluster"]["processes"]["b"]["locality"]["dcid"] = json!("east");
        assert!(!admitted(&status));
        status["cluster"]["processes"]["b"]["locality"]["dcid"] = json!("west");
        status["cluster"]["configuration"]["redundancy_mode"] = json!("single");
        assert!(!admitted(&status));
        assert!(!admitted(&Value::Null));
    }
}
