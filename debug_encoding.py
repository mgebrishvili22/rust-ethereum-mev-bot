import re
try:
    with open('benchmark_1h.log', 'r', encoding='utf-16') as f:
        content = f.read(1000)
        print(f"UTF-16 Read Success. Content: {content[:100]}")
except Exception as e:
    print(f"UTF-16 Read Failed: {e}")

try:
    with open('benchmark_1h.log', 'r', encoding='utf-8', errors='ignore') as f:
        content = f.read(1000)
        print(f"UTF-8 Read Success. Content: {content[:100]}")
except Exception as e:
    print(f"UTF-8 Read Failed: {e}")
