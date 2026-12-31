import orderbook

stats = orderbook.parse_to_arrow(
    "/Users/4118975/Downloads/S112825-v50.txt",          # plain or .gz — gzip is auto-detected
    "./output",
    batch_size=3_000_000,
)
print(stats)
# {'total_messages': ..., 'unknown_count': ..., 'max_unknown_streak': ...,
#  'timestamp_regressions': ..., 'elapsed_seconds': ..., 'unknown_types': {...}}
