---
'@cloudflare/flagship-go': minor
---

Support the rule-level `case_sensitive` field in local evaluation. When a rule sets `case_sensitive: false`, all of its conditions, including nested AND/OR clauses, compare case-insensitively for `equals`, `not_equals`, `contains`, `starts_with`, `ends_with`, `in`, `not_in`, `has` and `not_has`. Absent or `true` keeps the existing case-sensitive behavior, and ordering operators and rollout bucketing are unaffected.
