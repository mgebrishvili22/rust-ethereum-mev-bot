import json
from collections import defaultdict

def analyze_competitor_data(file_path):
    with open(file_path, 'r') as f:
        data = json.load(f)
    
    pool_impact = defaultdict(lambda: {"count": 0, "profit": 0.0})
    
    for entry in data:
        tx_data = entry.get("data", {})
        mev_relation = tx_data.get("mevTxRelation", {})
        primary = mev_relation.get("primary", [])
        
        for tx in primary:
            to_addr = tx.get("to", "").lower()
            transfers = tx.get("transfers", [])
            # Simplified profit estimation: sum of absolute balance changes for tokens
            profit = 0.0
            for t in transfers:
                # Basic assumption: positive amount to a pool or negative out of it?
                # Without full balance tracking, we can't be precise, but we can see protocol activity
                amount = int(t.get("amount", 0)) / 1e18 # Approximate ETH value
                profit += amount
            
            pool_impact[to_addr]["count"] += 1
            pool_impact[to_addr]["profit"] += profit

    # Print top 10 pool addresses
    sorted_impact = sorted(pool_impact.items(), key=lambda x: x[1]["profit"], reverse=True)
    print("Rank | Address | Count | Total Est. Profit")
    for i, (addr, stats) in enumerate(sorted_impact[:10]):
        print(f"{i+1} | {addr} | {stats['count']} | {stats['profit']:.2f}")

analyze_competitor_data("C:/Users/Giorgi/competitor_wins_detail.json")
