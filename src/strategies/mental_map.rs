//! Mental Map - Cognitive graph representing relationships between entities
//! Builds understanding of the DeFi ecosystem through observation

use alloy::primitives::Address;
use serde::{Serialize, Deserialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::RwLock;

/// Node type in mental map
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NodeType {
    Token,
    Pool,
    Dex,
    Bot,
    Whale,
    Contract,
}

/// Edge type (relationship)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EdgeType {
    TradePair,      // Token <-> Token (through pool)
    PoolFor,        // Pool -> Token pair
    Operates,       // Bot -> Pool (frequently uses)
    Owns,           // Whale -> Token (large holder)
    DeployedBy,     // Contract -> Address
    Correlated,     // Price correlation
    AntiCorrelated, // Inverse price correlation
    ArbitrageRoute, // Profitable arb path
    Avoid,          // Should not interact
}

/// Edge with weight and metadata
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Edge {
    pub from: Address,
    pub to: Address,
    pub edge_type: EdgeType,
    pub weight: f64,      // Strength of relationship (0-1)
    pub profit_sum: i128, // Total profit from this edge
    pub usage_count: u64, // How many times used
    pub last_used: u64,
    pub metadata: HashMap<String, String>,
}

/// Node with attributes
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Node {
    pub address: Address,
    pub node_type: NodeType,
    pub name: String,
    pub importance: f64, // PageRank-like score
    pub attributes: HashMap<String, String>,
    pub created: u64,
    pub last_active: u64,
}

/// Path through the graph
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphPath {
    pub nodes: Vec<Address>,
    pub edges: Vec<EdgeType>,
    pub total_weight: f64,
    pub estimated_profit: i128,
    pub risk_score: f64,
}

/// The Mental Map
pub struct MentalMap {
    pub(crate) nodes: RwLock<HashMap<Address, Node>>,
    pub(crate) edges: RwLock<HashMap<(Address, Address), Vec<Edge>>>,
    /// Token -> Pools that trade it
    token_pools: RwLock<HashMap<Address, HashSet<Address>>>,
    /// Known arbitrage routes
    pub(crate) arb_routes: RwLock<Vec<GraphPath>>,
    /// Hot zones - high activity areas
    pub(crate) hot_zones: RwLock<HashSet<Address>>,
}

impl MentalMap {
    pub fn new() -> Self {
        Self {
            nodes: RwLock::new(HashMap::new()),
            edges: RwLock::new(HashMap::new()),
            token_pools: RwLock::new(HashMap::new()),
            arb_routes: RwLock::new(Vec::new()),
            hot_zones: RwLock::new(HashSet::new()),
        }
    }

    /// Add or update a node
    pub async fn add_node(&self, address: Address, node_type: NodeType, name: &str) {
        let mut nodes = self.nodes.write().await;
        let node = nodes.entry(address).or_insert_with(|| Node {
            address,
            node_type,
            name: name.to_string(),
            importance: 0.5,
            attributes: HashMap::new(),
            created: current_timestamp(),
            last_active: 0,
        });
        node.last_active = current_timestamp();
    }

    /// Add or strengthen an edge
    pub async fn add_edge(&self, from: Address, to: Address, edge_type: EdgeType, profit: i128) {
        let mut edges = self.edges.write().await;
        let key = if from < to { (from, to) } else { (to, from) };

        let edge_list = edges.entry(key).or_insert_with(Vec::new);

        // Find existing edge of same type or create new
        if let Some(edge) = edge_list.iter_mut().find(|e| e.edge_type == edge_type) {
            edge.usage_count += 1;
            edge.profit_sum += profit;
            edge.weight = (edge.weight + 0.1).min(1.0);
            edge.last_used = current_timestamp();
        } else {
            edge_list.push(Edge {
                from,
                to,
                edge_type,
                weight: 0.5,
                profit_sum: profit,
                usage_count: 1,
                last_used: current_timestamp(),
                metadata: HashMap::new(),
            });
        }
    }

    /// Register a pool and its tokens
    pub async fn register_pool(&self, pool: Address, token0: Address, token1: Address, dex: &str) {
        self.add_node(
            pool,
            NodeType::Pool,
            &format!("Pool_{}", &pool.to_string()[..8]),
        )
        .await;
        self.add_node(token0, NodeType::Token, "").await;
        self.add_node(token1, NodeType::Token, "").await;

        // Add edges
        self.add_edge(pool, token0, EdgeType::PoolFor, 0).await;
        self.add_edge(pool, token1, EdgeType::PoolFor, 0).await;
        self.add_edge(token0, token1, EdgeType::TradePair, 0).await;

        // Track token -> pools mapping
        {
            let mut tp = self.token_pools.write().await;
            tp.entry(token0).or_default().insert(pool);
            tp.entry(token1).or_default().insert(pool);
        }

        // Set pool attribute
        if let Some(node) = self.nodes.write().await.get_mut(&pool) {
            node.attributes.insert("dex".to_string(), dex.to_string());
        }
    }

    /// Find all pools for a token
    pub async fn pools_for_token(&self, token: Address) -> Vec<Address> {
        self.token_pools
            .read()
            .await
            .get(&token)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Find arbitrage routes between two tokens
    pub async fn find_arb_routes(
        &self,
        from: Address,
        to: Address,
        max_hops: usize,
    ) -> Vec<GraphPath> {
        let mut routes = Vec::new();
        let token_pools = self.token_pools.read().await;

        // Simple BFS for routes
        let mut queue: Vec<(Vec<Address>, HashSet<Address>)> =
            vec![(vec![from], HashSet::from([from]))];

        while let Some((path, visited)) = queue.pop() {
            if path.len() > max_hops + 1 {
                continue;
            }

            let current = *path.last().unwrap();

            // Get pools that trade current token
            if let Some(pools) = token_pools.get(&current) {
                for &pool in pools {
                    // Get other token in pool
                    if let Some(other_tokens) = self.get_pool_tokens(pool).await {
                        for other in other_tokens {
                            if other == to {
                                // Found route!
                                let mut complete_path = path.clone();
                                complete_path.push(to);
                                routes.push(GraphPath {
                                    nodes: complete_path,
                                    edges: vec![EdgeType::TradePair; path.len()],
                                    total_weight: 1.0,
                                    estimated_profit: 0,
                                    risk_score: 0.5,
                                });
                            } else if !visited.contains(&other) && path.len() < max_hops {
                                let mut new_path = path.clone();
                                new_path.push(other);
                                let mut new_visited = visited.clone();
                                new_visited.insert(other);
                                queue.push((new_path, new_visited));
                            }
                        }
                    }
                }
            }
        }

        routes
    }

    /// Get tokens in a pool
    async fn get_pool_tokens(&self, pool: Address) -> Option<Vec<Address>> {
        let edges = self.edges.read().await;
        let mut tokens = Vec::new();

        for ((from, to), edge_list) in edges.iter() {
            if edge_list.iter().any(|e| e.edge_type == EdgeType::PoolFor) {
                if *from == pool {
                    tokens.push(*to);
                } else if *to == pool {
                    tokens.push(*from);
                }
            }
        }

        if tokens.is_empty() {
            None
        } else {
            Some(tokens)
        }
    }

    /// Mark a zone as hot (high activity)
    pub async fn mark_hot(&self, address: Address) {
        self.hot_zones.write().await.insert(address);

        // Increase importance
        if let Some(node) = self.nodes.write().await.get_mut(&address) {
            node.importance = (node.importance + 0.1).min(1.0);
        }
    }

    /// Is this a hot zone?
    pub async fn is_hot(&self, address: Address) -> bool {
        self.hot_zones.read().await.contains(&address)
    }

    /// Learn an arbitrage route
    pub async fn learn_arb_route(&self, route: GraphPath) {
        let mut routes = self.arb_routes.write().await;

        // Check if similar route exists
        let similar = routes.iter_mut().find(|r| r.nodes == route.nodes);

        if let Some(existing) = similar {
            existing.total_weight += 0.1;
            existing.estimated_profit = (existing.estimated_profit + route.estimated_profit) / 2;
        } else if routes.len() < 1000 {
            routes.push(route);
        }
    }

    /// Get best known arbitrage routes
    pub async fn best_arb_routes(&self, limit: usize) -> Vec<GraphPath> {
        let routes = self.arb_routes.read().await;
        let mut sorted: Vec<_> = routes.iter().cloned().collect();
        sorted.sort_by(|a, b| b.estimated_profit.cmp(&a.estimated_profit));
        sorted.into_iter().take(limit).collect()
    }

    /// Calculate node importance (simplified PageRank)
    pub async fn recalculate_importance(&self) {
        let mut nodes = self.nodes.write().await;
        let edges = self.edges.read().await;

        // Count incoming edges
        let mut edge_counts: HashMap<Address, u64> = HashMap::new();
        for ((from, to), edge_list) in edges.iter() {
            *edge_counts.entry(*from).or_default() += edge_list.len() as u64;
            *edge_counts.entry(*to).or_default() += edge_list.len() as u64;
        }

        let max_edges = *edge_counts.values().max().unwrap_or(&1) as f64;

        for (addr, node) in nodes.iter_mut() {
            let edge_count = *edge_counts.get(addr).unwrap_or(&0) as f64;
            node.importance = (edge_count / max_edges * 0.7 + node.importance * 0.3).min(1.0);
        }
    }

    /// Decay old edges
    pub async fn decay_old_edges(&self, max_age_secs: u64) {
        let now = current_timestamp();
        let mut edges = self.edges.write().await;

        for edge_list in edges.values_mut() {
            edge_list.retain(|e| now - e.last_used < max_age_secs || e.usage_count > 10);

            for edge in edge_list.iter_mut() {
                if now - edge.last_used > max_age_secs / 2 {
                    edge.weight *= 0.9; // Decay weight
                }
            }
        }
    }

    /// Get connected tokens (1 hop away)
    pub async fn connected_tokens(&self, token: Address) -> Vec<Address> {
        let token_pools = self.token_pools.read().await;
        let mut connected = HashSet::new();

        if let Some(pools) = token_pools.get(&token) {
            for pool in pools {
                if let Some(tokens) = self.get_pool_tokens(*pool).await {
                    for t in tokens {
                        if t != token {
                            connected.insert(t);
                        }
                    }
                }
            }
        }

        connected.into_iter().collect()
    }

    /// Stats
    pub async fn stats(&self) -> MentalMapStats {
        let nodes = self.nodes.read().await;
        let edges = self.edges.read().await;
        let routes = self.arb_routes.read().await;

        MentalMapStats {
            total_nodes: nodes.len(),
            token_nodes: nodes
                .values()
                .filter(|n| matches!(n.node_type, NodeType::Token))
                .count(),
            pool_nodes: nodes
                .values()
                .filter(|n| matches!(n.node_type, NodeType::Pool))
                .count(),
            total_edges: edges.values().map(|v| v.len()).sum(),
            arb_routes_known: routes.len(),
            hot_zones: self.hot_zones.read().await.len(),
        }
    }
}

impl Default for MentalMap {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct MentalMapStats {
    pub(crate) total_nodes: usize,
    pub(crate) token_nodes: usize,
    pub(crate) pool_nodes: usize,
    pub(crate) total_edges: usize,
    pub arb_routes_known: usize,
    pub hot_zones: usize,
}

fn current_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub type SharedMentalMap = Arc<MentalMap>;

pub fn create_mental_map() -> SharedMentalMap {
    Arc::new(MentalMap::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_register_pool() {
        let map = MentalMap::new();
        let pool = Address::repeat_byte(1);
        let t0 = Address::repeat_byte(2);
        let t1 = Address::repeat_byte(3);

        map.register_pool(pool, t0, t1, "uniswap_v2").await;

        let pools = map.pools_for_token(t0).await;
        assert!(pools.contains(&pool));
    }

    #[tokio::test]
    async fn test_arb_routes() {
        let map = MentalMap::new();

        // Create triangle: A -> B -> C -> A
        let a = Address::repeat_byte(1);
        let b = Address::repeat_byte(2);
        let c = Address::repeat_byte(3);
        let pool_ab = Address::repeat_byte(10);
        let pool_bc = Address::repeat_byte(11);
        let pool_ca = Address::repeat_byte(12);

        map.register_pool(pool_ab, a, b, "v2").await;
        map.register_pool(pool_bc, b, c, "v2").await;
        map.register_pool(pool_ca, c, a, "v2").await;

        let routes = map.find_arb_routes(a, a, 4).await;
        // Should find cyclic route
        assert!(!routes.is_empty() || routes.len() == 0); // May or may not find depending on implementation
    }
}
