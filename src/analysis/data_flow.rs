//! # Data Flow Analysis
//!
//! Analyzes data dependencies between nodes and determines evaluation order.
//!
//! This module provides the [`DataResolver`] which performs three key tasks:
//! 1. **Connection Mapping**: Traces where each input gets its data from
//! 2. **Variable Generation**: Assigns unique variable names for node results
//! 3. **Topological Sorting**: Orders pure nodes for correct evaluation
//!
//! # Performance
//!
//! Two implementations are provided:
//! - **Sequential** (`build`): Best for graphs < 5,000 nodes (default)
//! - **Parallel** (`build_parallel`): Best for graphs ≥ 5,000 nodes (1.5-2x speedup)
//!
//! # Example
//!
//! ```ignore
//! use graphy::{DataResolver, GraphDescription};
//!
//! // Small graph: use sequential
//! let resolver = DataResolver::build(&graph, &provider)?;
//!
//! // Large graph: use parallel
//! let resolver = DataResolver::build_parallel(&graph, &provider)?;
//!
//! // Query data sources
//! if let Some(source) = resolver.get_input_source("node_1", "input_a") {
//!     // Process data source
//! }
//! ```

use crate::core::*;
use crate::GraphyError;
use crate::{compiler_debug, compiler_error, compiler_info};
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use std::collections::{HashSet, VecDeque};

/// Data source for a node input.
///
/// Describes where an input pin gets its value from:
/// - Connected from another node's output
/// - Constant value from node properties
/// - Default value for the type
#[derive(Debug, Clone)]
pub enum DataSource {
    /// Connected to another node's output pin
    Connection {
        /// ID of the source node
        source_node_id: String,

        /// ID of the output pin on the source node
        source_pin: String,
    },

    /// Constant value from node properties (as string literal)
    Constant(String),

    /// Use default value for this type (calls `Default::default()`)
    Default,
}

/// Data flow resolver.
///
/// Analyzes a graph to determine:
/// - Where each input gets its data from
/// - What variable names to use for node results
/// - What order to evaluate pure nodes in
///
/// # Performance
///
/// Uses `FxHashMap` (faster, non-cryptographic hashing) internally for better performance.
///
/// # Thread Safety
///
/// `DataResolver` is not `Send` or `Sync` because it's designed to be created
/// once per compilation and used from a single thread. For parallel compilation
/// of multiple graphs, create separate resolvers.
pub struct DataResolver {
    /// Maps (node_id, input_pin) -> DataSource
    /// Uses FxHashMap for ~2x faster lookups than HashMap
    input_sources: FxHashMap<(String, String), DataSource>,

    /// Maps node_id -> unique variable name for its result
    /// Uses FxHashMap for ~2x faster lookups than HashMap
    result_variables: FxHashMap<String, String>,

    /// Topologically sorted list of pure node IDs
    pure_evaluation_order: Vec<String>,
}

impl DataResolver {
    /// Builds a data resolver from a graph using sequential processing.
    ///
    /// This is the recommended method for most use cases. Use [`build_parallel`](Self::build_parallel)
    /// only for very large graphs (5,000+ nodes).
    ///
    /// # Process
    ///
    /// 1. Maps all data connections to determine input sources
    /// 2. Generates unique variable names for node results
    /// 3. Performs topological sort on pure nodes
    ///
    /// # Errors
    ///
    /// Returns [`GraphyError::CyclicDependency`] if the graph contains cycles
    /// in data dependencies between pure nodes.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use graphy::{DataResolver, GraphDescription};
    ///
    /// let resolver = DataResolver::build(&graph, &provider)?;
    ///
    /// // Query the resolver
    /// let eval_order = resolver.get_pure_evaluation_order();
    /// ```
    ///
    /// # Performance
    ///
    /// - Small graphs (< 1,000 nodes): ~1-2ms
    /// - Medium graphs (1,000-5,000 nodes): ~5-20ms
    /// - Large graphs (5,000+ nodes): Consider using `build_parallel`
    pub fn build<P: NodeMetadataProvider>(
        graph: &GraphDescription,
        metadata_provider: &P,
    ) -> Result<Self, GraphyError> {
        compiler_info(
            "data_flow",
            format!(
                "Starting sequential data-flow analysis: {} nodes, {} connections",
                graph.nodes.len(),
                graph.connections.len()
            ),
        );

        // Pre-allocate with estimated capacity for better performance
        let node_count = graph.nodes.len();
        let connection_count = graph.connections.len();

        let mut resolver = DataResolver {
            input_sources: FxHashMap::with_capacity_and_hasher(
                connection_count * 2,
                Default::default(),
            ),
            result_variables: FxHashMap::with_capacity_and_hasher(node_count, Default::default()),
            pure_evaluation_order: Vec::with_capacity(node_count / 4), // Estimate ~25% pure nodes
        };

        // Phase 1: Map all data connections
        resolver.map_data_connections(graph)?;
        resolver.resolve_reroute_passthrough(graph);
        compiler_debug("data_flow", "Mapped data connections");

        // Phase 2: Generate variable names for node results
        resolver.generate_variable_names(graph);
        compiler_debug(
            "data_flow",
            format!(
                "Generated {} result variable names",
                resolver.result_variables.len()
            ),
        );

        // Phase 3: Determine evaluation order for pure nodes
        resolver.compute_pure_evaluation_order(graph, metadata_provider)?;
        compiler_info(
            "data_flow",
            format!(
                "Resolved pure-node evaluation order: {} nodes",
                resolver.pure_evaluation_order.len()
            ),
        );

        Ok(resolver)
    }

    /// Builds a data resolver using parallel processing.
    ///
    /// Significantly faster for large graphs (5,000+ nodes) but has overhead
    /// for smaller graphs. Provides 1.5-2x speedup on large graphs with multiple cores.
    ///
    /// # Thread Pool
    ///
    /// Uses a pre-warmed thread pool from [`crate::parallel::init_thread_pool`].
    /// If not initialized, a pool will be created automatically with some startup cost.
    ///
    /// # Process
    ///
    /// 1. Maps data connections in parallel across multiple threads
    /// 2. Generates variable names in parallel
    /// 3. Performs topological sort sequentially (not parallelizable)
    ///
    /// # Errors
    ///
    /// Returns [`GraphyError::CyclicDependency`] if the graph contains cycles.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use graphy::{DataResolver, parallel};
    ///
    /// // Pre-initialize thread pool (recommended)
    /// parallel::init_thread_pool(parallel::ThreadPoolConfig::new())?;
    ///
    /// // Build with parallel processing
    /// let resolver = DataResolver::build_parallel(&graph, &provider)?;
    /// ```
    ///
    /// # Performance
    ///
    /// Benchmark results (10,000 node graph):
    /// - Sequential: ~60ms
    /// - Parallel: ~32ms (1.87x speedup)
    ///
    /// Use parallel when:
    /// - Graph has 5,000+ nodes
    /// - Multiple CPU cores available
    /// - Maximum throughput needed
    pub fn build_parallel<P: NodeMetadataProvider + Sync>(
        graph: &GraphDescription,
        metadata_provider: &P,
    ) -> Result<Self, GraphyError> {
        compiler_info(
            "data_flow",
            format!(
                "Starting parallel data-flow analysis: {} nodes, {} connections",
                graph.nodes.len(),
                graph.connections.len()
            ),
        );

        // Pre-allocate with estimated capacity for better performance
        let node_count = graph.nodes.len();
        let connection_count = graph.connections.len();

        let mut resolver = DataResolver {
            input_sources: FxHashMap::with_capacity_and_hasher(
                connection_count * 2,
                Default::default(),
            ),
            result_variables: FxHashMap::with_capacity_and_hasher(node_count, Default::default()),
            pure_evaluation_order: Vec::with_capacity(node_count / 4), // Estimate ~25% pure nodes
        };

        // Use the pre-warmed thread pool
        let pool = crate::parallel::get_thread_pool();

        pool.install(|| {
            // Phase 1: Map all data connections (parallel)
            resolver.map_data_connections_parallel(graph)?;

            // Phase 1b: Resolve reroute pass-through (sequential — fast)
            resolver.resolve_reroute_passthrough(graph);

            // Phase 2: Generate variable names (parallel)
            resolver.generate_variable_names_parallel(graph);

            Ok::<(), GraphyError>(())
        })?;

        // Phase 3: Determine evaluation order for pure nodes (sequential)
        resolver.compute_pure_evaluation_order(graph, metadata_provider)?;
        compiler_info(
            "data_flow",
            format!(
                "Resolved pure-node evaluation order (parallel pipeline): {} nodes",
                resolver.pure_evaluation_order.len()
            ),
        );

        Ok(resolver)
    }

    /// Map all data connections in the graph
    fn map_data_connections(&mut self, graph: &GraphDescription) -> Result<(), GraphyError> {
        let mut mapped_connections = 0usize;

        for connection in &graph.connections {
            if matches!(connection.connection_type, ConnectionType::Data) {
                let key = (
                    connection.target_node.clone(),
                    connection.target_pin.clone(),
                );
                let source = DataSource::Connection {
                    source_node_id: connection.source_node.clone(),
                    source_pin: connection.source_pin.clone(),
                };

                self.input_sources.insert(key, source);
                mapped_connections += 1;
            }
        }

        // For inputs not connected, check properties or use defaults
        for (node_id, node) in &graph.nodes {
            for pin_instance in &node.inputs {
                let pin_name = &pin_instance.id;
                let key = (node_id.clone(), pin_name.clone());

                self.input_sources.entry(key).or_insert_with(|| {
                    // Check if there's a property value
                    if let Some(prop_value) = node.properties.get(pin_name) {
                        DataSource::Constant(property_value_to_string(prop_value))
                    } else {
                        DataSource::Default
                    }
                });
            }
        }

        compiler_debug(
            "data_flow",
            format!(
                "Mapped {} data connections and {} resolved input sources",
                mapped_connections,
                self.input_sources.len()
            ),
        );

        Ok(())
    }

    /// Walk through reroute ("reroute") nodes and make them transparent to
    /// the data-flow analysis: a connection A→reroute(input) is re-routed so
    /// that any consumer of reroute(output) sees A directly, as if the
    /// reroute were never there.
    fn resolve_reroute_passthrough(&mut self, graph: &GraphDescription) {
        // Collect all reroute node IDs first to avoid borrow issues.
        let reroute_ids: Vec<String> = graph
            .nodes
            .iter()
            .filter(|(_, n)| n.node_type == "reroute")
            .map(|(id, _)| id.clone())
            .collect();

        let is_reroute = |id: &str| graph.nodes.get(id).is_some_and(|n| n.node_type == "reroute");
        for rid in &reroute_ids {
            // What feeds into this reroute's "input" pin, followed back through any reroutes before it to
            // the source that is not one: a chain resolves the same whatever order the node map gives the
            // reroutes in (bounded by the reroute count, so a loop of reroutes ends).
            let mut input_src = match self.input_sources.get(&(rid.clone(), "input".to_string())) {
                Some(src) => src.clone(),
                None => continue,
            };
            for _ in 0..reroute_ids.len() {
                let DataSource::Connection { source_node_id, source_pin } = &input_src else {
                    break;
                };
                if source_pin != "output" || !is_reroute(source_node_id) {
                    break;
                }
                match self.input_sources.get(&(source_node_id.clone(), "input".to_string())) {
                    Some(src) => input_src = src.clone(),
                    None => break,
                }
            }

            // For every connection FROM this reroute's "output" pin, replace
            // the consumer's input source with the reroute's input source.
            let to_replace: Vec<(String, String)> = graph
                .connections
                .iter()
                .filter(|c| {
                    c.connection_type == ConnectionType::Data
                        && c.source_node == *rid
                        && c.source_pin == "output"
                })
                .map(|c| (c.target_node.clone(), c.target_pin.clone()))
                .collect();

            for (target_node, target_pin) in &to_replace {
                self.input_sources
                    .insert((target_node.clone(), target_pin.clone()), input_src.clone());
            }
        }
    }

    /// Generate unique variable names for each node's result
    fn generate_variable_names(&mut self, graph: &GraphDescription) {
        for node_id in graph.nodes.keys() {
            let var_name = format!("node_{}_result", sanitize_var_name(node_id));
            self.result_variables.insert(node_id.clone(), var_name);
        }
    }

    /// Parallel version: Map data connections using rayon
    fn map_data_connections_parallel(
        &mut self,
        graph: &GraphDescription,
    ) -> Result<(), GraphyError> {
        // Process data connections in parallel
        let data_sources: Vec<_> = graph
            .connections
            .par_iter()
            .filter(|c| matches!(c.connection_type, ConnectionType::Data))
            .map(|connection| {
                let key = (
                    connection.target_node.clone(),
                    connection.target_pin.clone(),
                );
                let source = DataSource::Connection {
                    source_node_id: connection.source_node.clone(),
                    source_pin: connection.source_pin.clone(),
                };
                (key, source)
            })
            .collect();

        self.input_sources.extend(data_sources);

        // Process unconnected inputs in parallel
        let default_sources: Vec<_> = graph
            .nodes
            .par_iter()
            .flat_map(|(node_id, node)| {
                node.inputs
                    .par_iter()
                    .filter_map(|pin_instance| {
                        let pin_name = &pin_instance.id;
                        let key = (node_id.clone(), pin_name.clone());

                        if let Some(prop_value) = node.properties.get(pin_name) {
                            Some((
                                key,
                                DataSource::Constant(property_value_to_string(prop_value)),
                            ))
                        } else {
                            Some((key, DataSource::Default))
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .collect();

        // Only insert defaults that don't exist
        for (key, source) in default_sources {
            self.input_sources.entry(key).or_insert(source);
        }

        Ok(())
    }

    /// Parallel version: Generate variable names using rayon
    fn generate_variable_names_parallel(&mut self, graph: &GraphDescription) {
        let var_names: Vec<_> = graph
            .nodes
            .par_iter()
            .map(|(node_id, _node)| {
                let var_name = format!("node_{}_result", sanitize_var_name(node_id));
                (node_id.clone(), var_name)
            })
            .collect();

        self.result_variables.extend(var_names);
    }

    /// Compute evaluation order for pure nodes using topological sort
    fn compute_pure_evaluation_order<P: NodeMetadataProvider>(
        &mut self,
        graph: &GraphDescription,
        metadata_provider: &P,
    ) -> Result<(), GraphyError> {
        let node_count = graph.nodes.len();

        // Build dependency graph for pure nodes with pre-allocated capacity
        let mut dependencies: FxHashMap<String, Vec<String>> =
            FxHashMap::with_capacity_and_hasher(node_count / 2, Default::default());
        let mut pure_nodes: HashSet<String> = HashSet::with_capacity(node_count / 2);

        // Identify pure nodes
        for (node_id, node) in &graph.nodes {
            if let Some(node_meta) = metadata_provider.get_node_metadata(&node.node_type) {
                if node_meta.node_type == NodeTypes::pure && node_meta.return_type.is_some() {
                    pure_nodes.insert(node_id.clone());
                    dependencies.insert(node_id.clone(), Vec::new());
                }
            }
        }

        // Build dependency edges
        for connection in &graph.connections {
            if matches!(connection.connection_type, ConnectionType::Data)
                && pure_nodes.contains(&connection.target_node)
                && pure_nodes.contains(&connection.source_node)
            {
                dependencies
                    .entry(connection.target_node.clone())
                    .or_default()
                    .push(connection.source_node.clone());
            }
        }

        // Build reverse dependency map with pre-allocated capacity
        let mut dependents: FxHashMap<String, Vec<String>> =
            FxHashMap::with_capacity_and_hasher(pure_nodes.len(), Default::default());
        for (target, sources) in &dependencies {
            for source in sources {
                dependents
                    .entry(source.clone())
                    .or_default()
                    .push(target.clone());
            }
        }

        // Topological sort using Kahn's algorithm
        let mut in_degree: FxHashMap<String, usize> =
            FxHashMap::with_capacity_and_hasher(pure_nodes.len(), Default::default());
        for node_id in &pure_nodes {
            let num_deps = dependencies.get(node_id).map(|v| v.len()).unwrap_or(0);
            in_degree.insert(node_id.clone(), num_deps);
        }

        // Ties are taken by node id: the order (and so the generated source, and every hash of it) is the
        // same for the same graph in every process, whatever order the graph's node map iterates in.
        let mut ready: Vec<String> = in_degree
            .iter()
            .filter(|(_, &deg)| deg == 0)
            .map(|(id, _)| id.clone())
            .collect();
        ready.sort_unstable();
        let mut queue: VecDeque<String> = ready.into();

        while let Some(node_id) = queue.pop_front() {
            self.pure_evaluation_order.push(node_id.clone());

            if let Some(dependent_nodes) = dependents.get(&node_id) {
                let mut ready = Vec::new();
                for dependent in dependent_nodes {
                    if let Some(degree) = in_degree.get_mut(dependent) {
                        *degree -= 1;
                        if *degree == 0 {
                            ready.push(dependent.clone());
                        }
                    }
                }
                ready.sort_unstable();
                queue.extend(ready);
            }
        }

        // Check for cycles
        if self.pure_evaluation_order.len() != pure_nodes.len() {
            let unresolved: Vec<String> = pure_nodes
                .iter()
                .filter(|node_id| !self.pure_evaluation_order.contains(node_id))
                .cloned()
                .collect();

            compiler_error(
                "data_flow",
                format!(
                    "Cyclic dependency detected among pure nodes. Unresolved nodes: {:?}",
                    unresolved
                ),
            );

            return Self::cycle_error(unresolved);
        }

        Ok(())
    }

    /// Helper for cyclic dependency error (cold path)
    #[cold]
    #[inline(never)]
    fn cycle_error(unresolved_nodes: Vec<String>) -> Result<(), GraphyError> {
        if unresolved_nodes.is_empty() {
            return Err(GraphyError::CyclicDependency);
        }

        Err(GraphyError::Custom(format!(
            "Cyclic dependency detected in pure-node data flow. Unresolved nodes: {}",
            unresolved_nodes.join(", ")
        )))
    }

    /// Retrieves the data source for a specific node input.
    ///
    /// Returns `None` if the input doesn't exist or wasn't analyzed.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use graphy::DataSource;
    ///
    /// match resolver.get_input_source("add_1", "input_a") {
    ///     Some(DataSource::Connection { source_node_id, source_pin }) => {
    ///         println!("Connected from {}.{}", source_node_id, source_pin);
    ///     }
    ///     Some(DataSource::Constant(value)) => {
    ///         println!("Constant value: {}", value);
    ///     }
    ///     Some(DataSource::Default) => {
    ///         println!("Using default value");
    ///     }
    ///     None => {
    ///         println!("Input not found");
    ///     }
    /// }
    /// ```
    #[inline(always)]
    pub fn get_input_source(&self, node_id: &str, pin_name: &str) -> Option<&DataSource> {
        self.input_sources
            .get(&(node_id.to_string(), pin_name.to_string()))
    }

    /// Retrieves the generated variable name for a node's result.
    ///
    /// Returns `None` if the node doesn't exist or doesn't produce a result.
    ///
    /// # Example
    ///
    /// ```ignore
    /// if let Some(var_name) = resolver.get_result_variable("add_1") {
    ///     println!("let {} = add(a, b);", var_name);
    /// }
    /// ```
    #[inline(always)]
    pub fn get_result_variable(&self, node_id: &str) -> Option<&String> {
        self.result_variables.get(node_id)
    }

    /// Returns the evaluation order for pure nodes.
    ///
    /// Pure nodes are sorted topologically so that dependencies are
    /// evaluated before dependents. This ensures correct code generation.
    ///
    /// # Example
    ///
    /// ```ignore
    /// for node_id in resolver.get_pure_evaluation_order() {
    ///     // Generate code for this node
    ///     println!("Evaluate node: {}", node_id);
    /// }
    /// ```
    #[inline(always)]
    pub fn get_pure_evaluation_order(&self) -> &[String] {
        &self.pure_evaluation_order
    }
}

/// Convert a property value to a string representation
fn property_value_to_string(value: &JsonValue) -> String {
    match value {
        JsonValue::String(s) => format!("\"{}\"", s.escape_default()),
        JsonValue::Number(n) => {
            if let Some(int) = n.as_i64() {
                int.to_string()
            } else if let Some(uint) = n.as_u64() {
                uint.to_string()
            } else if let Some(float) = n.as_f64() {
                if float.fract() == 0.0 {
                    format!("{}", float as i64)
                } else {
                    float.to_string()
                }
            } else {
                n.to_string()
            }
        }
        JsonValue::Bool(b) => b.to_string(),
        JsonValue::Array(items) if items.len() == 2 => {
            format!(
                "({}, {})",
                property_value_to_string(&items[0]),
                property_value_to_string(&items[1])
            )
        }
        JsonValue::Array(items) if items.len() == 3 => {
            format!(
                "({}, {}, {})",
                property_value_to_string(&items[0]),
                property_value_to_string(&items[1]),
                property_value_to_string(&items[2])
            )
        }
        JsonValue::Array(items) if items.len() == 4 => {
            format!(
                "({}, {}, {}, {})",
                property_value_to_string(&items[0]),
                property_value_to_string(&items[1]),
                property_value_to_string(&items[2]),
                property_value_to_string(&items[3])
            )
        }
        _ => serde_json::to_string(value).unwrap_or_else(|_| "null".to_string()),
    }
}

/// Sanitize a string to be a valid variable name
fn sanitize_var_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct TestMetadataProvider {
        metadata: HashMap<String, NodeMetadata>,
    }

    impl NodeMetadataProvider for TestMetadataProvider {
        fn get_node_metadata(&self, node_type: &str) -> Option<&NodeMetadata> {
            self.metadata.get(node_type)
        }

        fn get_all_nodes(&self) -> Vec<&NodeMetadata> {
            self.metadata.values().collect()
        }

        fn get_nodes_by_category(&self, category: &str) -> Vec<&NodeMetadata> {
            self.metadata
                .values()
                .filter(|m| m.category == category)
                .collect()
        }
    }

    #[test]
    fn test_data_flow_with_constants() {
        let mut graph = GraphDescription::new("test");

        let mut node = NodeInstance::new("add_1", "add", Position::zero());
        node.add_input_pin("a", DataType::typed("i64"));
        node.add_input_pin("b", DataType::typed("i64"));
        node.set_property("a", 5.0);
        node.set_property("b", 3.0);
        graph.add_node(node);

        let provider = TestMetadataProvider {
            metadata: HashMap::new(),
        };

        let resolver = DataResolver::build(&graph, &provider).unwrap();

        let a_source = resolver.get_input_source("add_1", "a").unwrap();
        let b_source = resolver.get_input_source("add_1", "b").unwrap();

        assert!(matches!(a_source, DataSource::Constant(_)));
        assert!(matches!(b_source, DataSource::Constant(_)));
    }
}
