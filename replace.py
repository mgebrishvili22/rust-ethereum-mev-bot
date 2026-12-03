import re
with open('src/strategies/flash_loan_arb.rs', 'r', encoding='utf-8') as f:
    text = f.read()

pattern = r'for \(addr, next_token\) in path \{\s+let pool = self\.state\.pools\.get\(addr\)\?\.clone\(\);\s+let res = compute_pool_impact'
rep = r'for (addr, next_token) in path {\n            let pool = self.state.pools.get(addr)?.clone();\n            if provider.name == \"Balancer\" && matches!(pool.variant, crate::state::pool::PoolVariant::BalancerV2(_)) { return None; }\n            let res = compute_pool_impact'

new_text = re.sub(pattern, rep, text)

with open('src/strategies/flash_loan_arb.rs', 'w', encoding='utf-8') as f:
    f.write(new_text)

if new_text != text:
    print('Edited successfully!')
else:
    print('Failed to replace.')
