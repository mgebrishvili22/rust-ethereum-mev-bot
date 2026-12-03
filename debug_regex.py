import re
with open('benchmark_1h.log', 'r', encoding='utf-8', errors='ignore') as f:
    content = f.read(100000) # Read first 100k
    matches = re.findall(r"FOUND: profit=\$([\d\.]+)", content, re.I)
    print(f"Found matches: {matches}")
