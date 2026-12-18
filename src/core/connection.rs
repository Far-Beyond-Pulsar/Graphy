//! # Connection Representation
//!
//! Data structures for connections between nodes in the graph.
//!
//! Connections link pins on different nodes and can carry either:
//! - **Data**: Values flowing between computational nodes
//! - **Execution**: Control flow between operations
//!
//! # Example
//!
//! ```
//! use graphy::{Connection, ConnectionType};
//!
//! // Data connection
//! let data_conn = Connection::data("add_1", "result", "print_1", "value");
//!
//! // Execution connection
//! let exec_conn = Connection::execution("start", "exec", "print_1", "exec");
//! ```

use serde::{Deserialize, Serialize};

/// Type of connection between nodes.
///
/// Determines whether the connection carries data values or execution flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectionType {
    /// Data connection that passes values between nodes
    ///
    /// Data flows from an output pin to an input pin, transferring computed values.
    Data,

    /// Execution connection that determines control flow
    ///
    /// Execution flows from one node to the next, determining the order of operations.
    Execution,
}

/// A connection between two pins on different nodes.
///
/// Connections are validated during the analysis phase to ensure:
/// - Both nodes exist
/// - Both pins exist  
/// - Pin types are compatible
/// - No circular dependencies (for data connections)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Connection {
    /// Stable edge id when the document carries one (authored Blueprint
    /// assets do). Connections are otherwise identified by their endpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,

    /// ID of the source node
    pub source_node: String,

    /// ID of the output pin on the source node
    pub source_pin: String,

    /// ID of the target node
    pub target_node: String,

    /// ID of the input pin on the target node
    pub target_pin: String,

    /// Type of connection (data or execution)
    pub connection_type: ConnectionType,
}

impl Connection {
    /// What this wire occupies: a data input takes one wire and an execution
    /// output drives one, so two documents are merged by this.
    pub fn slot_key(&self) -> String {
        match self.connection_type {
            ConnectionType::Execution => format!("out|{}|{}", self.source_node, self.source_pin),
            ConnectionType::Data => format!("in|{}|{}", self.target_node, self.target_pin),
        }
    }

    /// Creates a new connection with the specified type.
    ///
    /// # Example
    ///
    /// ```
    /// use graphy::{Connection, ConnectionType};
    ///
    /// let conn = Connection::new(
    ///     "node_1", "out",
    ///     "node_2", "in",
    ///     ConnectionType::Data
    /// );
    /// ```
    #[inline]
    pub fn new(
        source_node: impl Into<String>,
        source_pin: impl Into<String>,
        target_node: impl Into<String>,
        target_pin: impl Into<String>,
        connection_type: ConnectionType,
    ) -> Self {
        Self {
            id: None,
            source_node: source_node.into(),
            source_pin: source_pin.into(),
            target_node: target_node.into(),
            target_pin: target_pin.into(),
            connection_type,
        }
    }

    /// Creates a data connection.
    ///
    /// Convenience method equivalent to `new(..., ConnectionType::Data)`.
    ///
    /// # Example
    ///
    /// ```
    /// use graphy::Connection;
    ///
    /// let conn = Connection::data("add", "result", "print", "value");
    /// ```
    #[inline]
    pub fn data(
        source_node: impl Into<String>,
        source_pin: impl Into<String>,
        target_node: impl Into<String>,
        target_pin: impl Into<String>,
    ) -> Self {
        Self::new(
            source_node,
            source_pin,
            target_node,
            target_pin,
            ConnectionType::Data,
        )
    }

    /// Creates an execution connection.
    ///
    /// Convenience method equivalent to `new(..., ConnectionType::Execution)`.
    ///
    /// # Example
    ///
    /// ```
    /// use graphy::Connection;
    ///
    /// let conn = Connection::execution("start", "exec", "print", "exec");
    /// ```
    #[inline]
    pub fn execution(
        source_node: impl Into<String>,
        source_pin: impl Into<String>,
        target_node: impl Into<String>,
        target_pin: impl Into<String>,
    ) -> Self {
        Self::new(
            source_node,
            source_pin,
            target_node,
            target_pin,
            ConnectionType::Execution,
        )
    }
}

#[cfg(test)]
mod slot_key_tests {
    use super::*;

    #[test]
    fn wires_that_cannot_both_exist_share_a_key() {
        let wire = |source: &str, target: &str, kind| Connection::new(source, "out", target, "in", kind);
        // A data input takes one wire; a data output fans out.
        let data = |s, t| wire(s, t, ConnectionType::Data).slot_key();
        assert_eq!(data("a", "x"), data("b", "x"));
        assert_ne!(data("a", "x"), data("a", "y"));
        // An execution output drives one; an execution input takes many.
        let exec = |s, t| wire(s, t, ConnectionType::Execution).slot_key();
        assert_eq!(exec("a", "x"), exec("a", "y"));
        assert_ne!(exec("a", "x"), exec("b", "x"));
    }
}
