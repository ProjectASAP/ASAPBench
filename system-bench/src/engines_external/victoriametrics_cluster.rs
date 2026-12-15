use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use aqpbm_core::harness::cgroup::CgroupSource;
use aqpbm_core::harness::server_machines::{HostAccess, NetworkInterface, ServerComponent};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClusterDeployment {
    #[serde(default)]
    pub tenant: u32,
    pub storage_nodes: Vec<StorageNode>,
    pub insert_entry_points: Vec<InsertEntryPoint>,
    pub select_entry_points: Vec<SelectEntryPoint>,
    #[serde(default)]
    pub machines: Vec<Machine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageNode {
    pub name: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_group: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InsertEntryPoint {
    pub name: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routing_groups: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectEntryPoint {
    pub name: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Machine {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_destination: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_interface: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cgroup_directories: BTreeMap<String, PathBuf>,
}

impl ClusterDeployment {
    pub fn read(path: &Path) -> Result<ClusterDeployment, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| format!("reading {}: {error}", path.display()))?;
        let deployment: ClusterDeployment = serde_json::from_str(&text)
            .map_err(|error| format!("parsing {}: {error}", path.display()))?;
        deployment
            .check()
            .map_err(|error| format!("{}: {error}", path.display()))?;
        Ok(deployment)
    }

    pub fn check(&self) -> Result<(), String> {
        if self.storage_nodes.is_empty()
            || self.insert_entry_points.is_empty()
            || self.select_entry_points.is_empty()
        {
            return Err(
                "a cluster needs at least one storage node, one insert entry point and one select entry point"
                    .into(),
            );
        }
        let mut names = BTreeSet::new();
        for (name, url) in self.component_urls() {
            if !names.insert(name) {
                return Err(format!("two components are named {name}"));
            }
            if !url.starts_with("http://") && !url.starts_with("https://") {
                return Err(format!(
                    "component {name}: {url} is not an http:// or https:// URL"
                ));
            }
        }
        let mut routing_groups = BTreeSet::new();
        let mut default_inserts = 0;
        for entry in &self.insert_entry_points {
            default_inserts += entry.routing_groups.is_empty() as usize;
            for group in &entry.routing_groups {
                if !routing_groups.insert(group.as_str()) {
                    return Err(format!(
                        "routing group {group} is listed by more than one insert entry point"
                    ));
                }
            }
        }
        if default_inserts > 1 {
            return Err(
                "more than one insert entry point lists no routing groups: at most one receives the data of no listed group"
                    .into(),
            );
        }
        let mut scopes = BTreeSet::new();
        let mut default_selects = 0;
        for entry in &self.select_entry_points {
            default_selects += entry.scopes.is_empty() as usize;
            for scope in &entry.scopes {
                if !scopes.insert(scope.as_str()) {
                    return Err(format!(
                        "scope {scope} is listed by more than one select entry point"
                    ));
                }
            }
        }
        if default_selects > 1 {
            return Err(
                "more than one select entry point lists no scopes: at most one answers a run with no listed scope"
                    .into(),
            );
        }
        let mut machines = BTreeSet::new();
        let mut placed = BTreeSet::new();
        for machine in &self.machines {
            if !machines.insert(machine.name.as_str()) {
                return Err(format!("two machines are named {}", machine.name));
            }
            for component in machine.cgroup_directories.keys() {
                if !names.contains(component.as_str()) {
                    return Err(format!(
                        "machine {} names the control group of {component}, which is no component",
                        machine.name
                    ));
                }
                if !placed.insert(component.as_str()) {
                    return Err(format!(
                        "the control group of {component} is named on more than one machine"
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn component_urls(&self) -> impl Iterator<Item = (&str, &str)> {
        self.storage_nodes
            .iter()
            .map(|node| (node.name.as_str(), node.url.as_str()))
            .chain(
                self.insert_entry_points
                    .iter()
                    .map(|entry| (entry.name.as_str(), entry.url.as_str())),
            )
            .chain(
                self.select_entry_points
                    .iter()
                    .map(|entry| (entry.name.as_str(), entry.url.as_str())),
            )
    }

    pub fn insert_base(&self, entry: &InsertEntryPoint) -> String {
        format!(
            "{}/insert/{}/prometheus",
            entry.url.trim_end_matches('/'),
            self.tenant
        )
    }

    pub fn select_base(&self, entry: &SelectEntryPoint) -> String {
        format!(
            "{}/select/{}/prometheus",
            entry.url.trim_end_matches('/'),
            self.tenant
        )
    }

    pub fn delete_series_url(&self, entry: &SelectEntryPoint) -> String {
        format!(
            "{}/delete/{}/prometheus/api/v1/admin/tsdb/delete_series",
            entry.url.trim_end_matches('/'),
            self.tenant
        )
    }

    pub fn insert_for(&self, routing_group: Option<&str>) -> Result<usize, String> {
        let listed = routing_group.and_then(|group| {
            self.insert_entry_points
                .iter()
                .position(|entry| entry.routing_groups.iter().any(|g| g == group))
        });
        listed
            .or_else(|| {
                self.insert_entry_points
                    .iter()
                    .position(|entry| entry.routing_groups.is_empty())
            })
            .ok_or_else(|| match routing_group {
                Some(group) => format!(
                    "no insert entry point lists routing group {group}, and none receives the data of unlisted groups"
                ),
                None => "data without a region needs an insert entry point that lists no routing groups".into(),
            })
    }

    pub fn select_for(&self, scope: Option<&str>) -> Result<&SelectEntryPoint, String> {
        let listed = scope.and_then(|scope| {
            self.select_entry_points
                .iter()
                .find(|entry| entry.scopes.iter().any(|s| s == scope))
        });
        listed
            .or_else(|| {
                self.select_entry_points
                    .iter()
                    .find(|entry| entry.scopes.is_empty())
            })
            .or_else(|| match self.select_entry_points.as_slice() {
                [only] if scope.is_none() => Some(only),
                _ => None,
            })
            .ok_or_else(|| match scope {
                Some(scope) => format!(
                    "no select entry point lists scope {scope}, and none answers unlisted scopes"
                ),
                None => "give the scope (--victoriametrics-scope): every select entry point lists its scopes".into(),
            })
    }

    fn access(machine: &Machine, ssh_program: &str) -> HostAccess {
        match &machine.ssh_destination {
            Some(destination) => HostAccess::Ssh {
                ssh_program: ssh_program.to_string(),
                destination: destination.clone(),
            },
            None => HostAccess::Local,
        }
    }

    pub fn server_components(&self, ssh_program: &str) -> Vec<ServerComponent> {
        let mut components = Vec::new();
        for (name, _) in self.component_urls() {
            for machine in &self.machines {
                let Some(directory) = machine.cgroup_directories.get(name) else {
                    continue;
                };
                let cgroup = match &machine.ssh_destination {
                    Some(host) => CgroupSource::Remote {
                        ssh_program: ssh_program.to_string(),
                        host: host.clone(),
                        cgroup_directory: directory.clone(),
                    },
                    None => CgroupSource::Local(directory.clone()),
                };
                components.push(ServerComponent {
                    name: name.to_string(),
                    machine: machine.name.clone(),
                    cgroup,
                });
            }
        }
        components
    }

    pub fn network_interfaces(&self, ssh_program: &str) -> Vec<NetworkInterface> {
        self.machines
            .iter()
            .filter_map(|machine| {
                Some(NetworkInterface {
                    machine: machine.name.clone(),
                    access: Self::access(machine, ssh_program),
                    interface: machine.network_interface.clone()?,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> ClusterDeployment {
        serde_json::from_str(
            r#"{
              "tenant": 0,
              "storage_nodes": [
                {"name": "storage-east", "url": "http://10.0.0.1:8482", "routing_group": "east"},
                {"name": "storage-west", "url": "http://10.0.0.2:8482", "routing_group": "west"}
              ],
              "insert_entry_points": [
                {"name": "insert-east", "url": "http://10.0.0.2:8480", "routing_groups": ["east"]},
                {"name": "insert-west", "url": "http://10.0.0.2:8490", "routing_groups": ["west"]}
              ],
              "select_entry_points": [
                {"name": "select-east", "url": "http://10.0.0.2:8481", "scopes": ["east"]},
                {"name": "select-west", "url": "http://10.0.0.2:8491", "scopes": ["west"]},
                {"name": "select-all", "url": "http://10.0.0.2:8501"}
              ],
              "machines": [
                {"name": "a", "ssh_destination": "bench@10.0.0.1", "network_interface": "eth1",
                 "cgroup_directories": {"storage-east": "/sys/fs/cgroup/a.scope"}},
                {"name": "b", "network_interface": "eth1",
                 "cgroup_directories": {"storage-west": "/sys/fs/cgroup/b.scope",
                                        "select-all": "/sys/fs/cgroup/c.scope"}}
              ]
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn paths_carry_the_tenant() {
        let deployment = ClusterDeployment {
            tenant: 7,
            ..example()
        };
        assert_eq!(
            deployment.insert_base(&deployment.insert_entry_points[0]),
            "http://10.0.0.2:8480/insert/7/prometheus"
        );
        assert_eq!(
            deployment.select_base(&deployment.select_entry_points[0]),
            "http://10.0.0.2:8481/select/7/prometheus"
        );
        assert_eq!(
            deployment.delete_series_url(&deployment.select_entry_points[0]),
            "http://10.0.0.2:8481/delete/7/prometheus/api/v1/admin/tsdb/delete_series"
        );
    }

    #[test]
    fn data_goes_to_the_insert_entry_point_of_its_group_and_queries_to_the_select_of_their_scope() {
        let deployment = example();
        deployment.check().unwrap();
        assert_eq!(deployment.insert_for(Some("west")), Ok(1));
        assert!(deployment
            .insert_for(Some("north"))
            .unwrap_err()
            .contains("north"));
        assert!(deployment.insert_for(None).is_err());
        assert_eq!(
            deployment.select_for(Some("east")).unwrap().name,
            "select-east"
        );
        assert_eq!(
            deployment.select_for(Some("global")).unwrap().name,
            "select-all"
        );
        assert_eq!(deployment.select_for(None).unwrap().name, "select-all");
        let mut one_default = example();
        one_default.insert_entry_points[1].routing_groups.clear();
        assert_eq!(one_default.insert_for(Some("north")), Ok(1));
        assert_eq!(one_default.insert_for(None), Ok(1));
    }

    #[test]
    fn components_and_interfaces_come_from_the_machines() {
        let deployment = example();
        let components = deployment.server_components("ssh");
        let named: Vec<(&str, &str)> = components
            .iter()
            .map(|c| (c.name.as_str(), c.machine.as_str()))
            .collect();
        assert_eq!(
            named,
            vec![
                ("storage-east", "a"),
                ("storage-west", "b"),
                ("select-all", "b")
            ]
        );
        assert!(matches!(
            &components[0].cgroup,
            CgroupSource::Remote { host, .. } if host == "bench@10.0.0.1"
        ));
        assert!(matches!(&components[1].cgroup, CgroupSource::Local(_)));
        let interfaces = deployment.network_interfaces("ssh");
        assert_eq!(interfaces.len(), 2);
        assert_eq!(interfaces[1].access, HostAccess::Local);
    }

    #[test]
    fn a_deployment_that_routes_one_group_twice_or_names_an_unknown_component_is_refused() {
        let mut twice = example();
        twice.insert_entry_points[1].routing_groups = vec!["east".into()];
        assert!(twice.check().unwrap_err().contains("east"));
        let mut unknown = example();
        unknown.machines[0]
            .cgroup_directories
            .insert("storage-north".into(), "/x".into());
        assert!(unknown.check().unwrap_err().contains("storage-north"));
        let mut duplicate = example();
        duplicate.select_entry_points[1].name = "select-east".into();
        assert!(duplicate.check().unwrap_err().contains("select-east"));
        let mut no_url = example();
        no_url.storage_nodes[0].url = "10.0.0.1:8482".into();
        assert!(no_url.check().is_err());
    }
}
