use crate::pricing::math::get_amount_out;
use crate::state::State;
use alloy::primitives::Address;
use std::sync::Arc;

/// Multi-path split routing optimizer
///
/// áƒ™áƒáƒœáƒ™áƒ£áƒ áƒ”áƒœáƒ¢áƒ˜ áƒ˜áƒ§áƒ”áƒœáƒ”áƒ‘áƒ¡ split routing-áƒ¡ áƒ áƒáƒ›:
/// 1. áƒ¨áƒ”áƒáƒ›áƒªáƒ˜áƒ áƒáƒ¡ price impact áƒ—áƒ˜áƒ—áƒáƒ”áƒ£áƒš áƒžáƒ£áƒšáƒ–áƒ”
/// 2. áƒ›áƒ˜áƒ˜áƒ¦áƒáƒ¡ áƒ¡áƒáƒ£áƒ™áƒ”áƒ—áƒ”áƒ¡áƒ aggregate áƒ¤áƒáƒ¡áƒ˜
/// 3. áƒ’áƒáƒ›áƒáƒ˜áƒ§áƒ”áƒœáƒáƒ¡ áƒ§áƒ•áƒ”áƒšáƒ áƒ®áƒ”áƒšáƒ›áƒ˜áƒ¡áƒáƒ¬áƒ•áƒ“áƒáƒ›áƒ˜ áƒšáƒ˜áƒ™áƒ•áƒ˜áƒ“áƒáƒ‘áƒ
///
/// áƒ›áƒáƒ’áƒáƒšáƒ˜áƒ—áƒ˜: 100 ETH -> USDC
/// - 40 ETH áƒ’áƒáƒ•áƒáƒ¢áƒáƒ áƒáƒ— Uniswap V3 0.3% pool
/// - 35 ETH áƒ’áƒáƒ•áƒáƒ¢áƒáƒ áƒáƒ— Uniswap V2
/// - 25 ETH áƒ’áƒáƒ•áƒáƒ¢áƒáƒ áƒáƒ— Curve ETH/stETH -> stETH/USDC
pub struct SplitRouter {
    state: Arc<State>,
}

#[derive(Debug, Clone)]
pub struct SplitRoute {
    pub paths: Vec<RoutePath>,
    pub total_input: u128,
    pub total_output: u128,
    pub effective_price: f64,
}

#[derive(Debug, Clone)]
pub struct RoutePath {
    pub pools: Vec<Address>,
    pub input_amount: u128,
    pub output_amount: u128,
    pub share_percent: f64,
}

impl SplitRouter {
    pub fn new(state: Arc<State>) -> Self {
        Self { state }
    }

    /// Find optimal split across multiple paths
    /// Returns the best split configuration
    pub fn find_optimal_split(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: u128,
        max_paths: usize,
    ) -> Option<SplitRoute> {
        // 1. Find all possible paths from token_in to token_out
        let paths = self.find_all_paths(token_in, token_out, 3); // Max 3 hops

        if paths.is_empty() {
            return None;
        }

        // 2. If only one path, no split needed
        if paths.len() == 1 {
            let output = self.simulate_path(&paths[0], amount_in, token_in);
            return Some(SplitRoute {
                paths: vec![RoutePath {
                    pools: paths[0].clone(),
                    input_amount: amount_in,
                    output_amount: output,
                    share_percent: 100.0,
                }],
                total_input: amount_in,
                total_output: output,
                effective_price: output as f64 / amount_in as f64,
            });
        }

        // 3. Try different split ratios using gradient descent
        let best_split = self.optimize_split(&paths, amount_in, token_in, max_paths);

        Some(best_split)
    }

    /// Find all possible paths between two tokens (BFS)
    fn find_all_paths(
        &self,
        token_in: Address,
        token_out: Address,
        max_hops: usize,
    ) -> Vec<Vec<Address>> {
        let mut paths = Vec::new();
        let mut queue: Vec<(Address, Vec<Address>)> = vec![(token_in, vec![])];

        while let Some((current_token, current_path)) = queue.pop() {
            if current_path.len() > max_hops {
                continue;
            }

            // Find pools containing current_token
            for entry in self.state.pools.iter() {
                let pool = entry.value();

                // Skip if pool already in path
                if current_path.contains(&pool.address) {
                    continue;
                }

                let next_token = if pool.token0 == current_token {
                    Some(pool.token1)
                } else if pool.token1 == current_token {
                    Some(pool.token0)
                } else {
                    None
                };

                if let Some(next) = next_token {
                    let mut new_path = current_path.clone();
                    new_path.push(pool.address);

                    if next == token_out {
                        paths.push(new_path);
                    } else if new_path.len() < max_hops {
                        queue.push((next, new_path));
                    }
                }
            }
        }

        // Sort by path length (prefer shorter paths)
        paths.sort_by_key(|p| p.len());

        // Limit to top paths
        paths.truncate(10);

        paths
    }

    /// Simulate a path and return output amount
    fn simulate_path(&self, path: &[Address], amount_in: u128, start_token: Address) -> u128 {
        let mut current_amount = amount_in;
        let mut current_token = start_token;

        for pool_addr in path {
            let pool = match self.state.get_pool(pool_addr) {
                Some(p) => p,
                None => return 0,
            };

                        let next_token = if pool.token0 == current_token {
                pool.token1
            } else {
                pool.token0
            };
            current_amount = get_amount_out(&pool, current_amount, current_token, next_token);

            // Update current token
            current_token = next_token;;
        }

        current_amount
    }

    /// Optimize split ratios using iterative refinement
    fn optimize_split(
        &self,
        paths: &[Vec<Address>],
        total_amount: u128,
        token_in: Address,
        max_paths: usize,
    ) -> SplitRoute {
        let num_paths = paths.len().min(max_paths);

        // Start with equal split
        let mut splits: Vec<f64> = vec![1.0 / num_paths as f64; num_paths];

        // Iterative optimization (gradient-free)
        for _ in 0..20 {
            let mut best_improvement = 0.0;
            let mut best_from = 0;
            let mut best_to = 0;

            // Try shifting 5% from each path to each other path
            for i in 0..num_paths {
                for j in 0..num_paths {
                    if i == j || splits[i] < 0.05 {
                        continue;
                    }

                    let mut test_splits = splits.clone();
                    test_splits[i] -= 0.05;
                    test_splits[j] += 0.05;

                    let current_output =
                        self.evaluate_split(&splits, paths, total_amount, token_in);
                    let new_output =
                        self.evaluate_split(&test_splits, paths, total_amount, token_in);

                    let improvement = new_output as f64 - current_output as f64;
                    if improvement > best_improvement {
                        best_improvement = improvement;
                        best_from = i;
                        best_to = j;
                    }
                }
            }

            // Apply best improvement
            if best_improvement > 0.0 {
                splits[best_from] -= 0.05;
                splits[best_to] += 0.05;
            } else {
                break; // Converged
            }
        }

        // Build final route
        let mut route_paths = Vec::new();
        let mut total_output = 0u128;

        for (i, split) in splits.iter().enumerate() {
            if *split < 0.01 || i >= paths.len() {
                continue; // Skip negligible splits
            }

            let input = (total_amount as f64 * split) as u128;
            let output = self.simulate_path(&paths[i], input, token_in);

            route_paths.push(RoutePath {
                pools: paths[i].clone(),
                input_amount: input,
                output_amount: output,
                share_percent: split * 100.0,
            });

            total_output += output;
        }

        SplitRoute {
            paths: route_paths,
            total_input: total_amount,
            total_output,
            effective_price: total_output as f64 / total_amount as f64,
        }
    }

    /// Evaluate total output for a given split configuration
    fn evaluate_split(
        &self,
        splits: &[f64],
        paths: &[Vec<Address>],
        total_amount: u128,
        token_in: Address,
    ) -> u128 {
        let mut total_output = 0u128;

        for (i, split) in splits.iter().enumerate() {
            if i >= paths.len() || *split < 0.01 {
                continue;
            }

            let input = (total_amount as f64 * split) as u128;
            let output = self.simulate_path(&paths[i], input, token_in);
            total_output += output;
        }

        total_output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_split_router_creation() {
        let state = Arc::new(State::new());
        let router = SplitRouter::new(state);
        // Basic test to ensure router can be created
        assert!(true);
    }
}

