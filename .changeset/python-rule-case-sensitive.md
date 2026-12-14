---
'@cloudflare/flagship-python': minor
---

Support the rule-level `case_sensitive` flag in local evaluation. Rules with `case_sensitive: false` compare `equals`, `not_equals`, `contains`, `starts_with`, `ends_with`, `in`, `not_in`, `has` and `not_has` conditions case-insensitively, including nested AND/OR clauses. Ordering operators and rollout bucketing are unchanged, and an absent or `true` value keeps the existing case-sensitive behavior.
