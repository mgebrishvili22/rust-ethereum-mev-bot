import json

def normalize_and_extract_competitor_data(file_path):
    with open(file_path, 'r') as f:
        data = json.load(f)
    
    # Analyze top candidates
    candidates = []
    
    # Focus on the top 20 by estimated volume to keep simulation manageable
    for entry in data[:20]:
        tx_data = entry.get("data", {})
        tx_hash = tx_data.get("id")
        
        # Estimate REAL profit: (Total Output Token - Total Input Token)
        # Assuming last transfer in the list is the profit realized
        transfers = []
        for primary in tx_data.get("mevTxRelation", {}).get("primary", []):
            transfers.extend(primary.get("transfers", []))
            
        if not transfers: continue
            
        # Very rough normalization: last transfer is the profit/loss
        last = transfers[-1]
        amount = int(last.get("amount", 0))
        # Assuming USDC/USDT for now as a proxy, convert to ETH if needed
        profit = amount / 1e6 
        
        candidates.append({
            "hash": tx_hash,
            "pool": tx_data.get("mevTxRelation", {}).get("primary", [{}])[0].get("to"),
            "profit": profit
        })
    
    return candidates

if __name__ == "__main__":
    results = normalize_and_extract_competitor_data("C:/Users/Giorgi/competitor_wins_detail.json")
    print(json.dumps(results, indent=2))
