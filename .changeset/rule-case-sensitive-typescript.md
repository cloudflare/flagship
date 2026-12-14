---
'@cloudflare/flagship': minor
---

Support the rule-level `case_sensitive` field in local evaluation. When a rule sets `case_sensitive: false`, its conditions, including nested AND/OR clauses, compare `equals`, `not_equals`, `contains`, `starts_with`, `ends_with`, `in`, `not_in`, `has` and `not_has` case-insensitively using simple lowercasing. Ordering operators and rollout bucketing are unaffected. Absent or `true` keeps the existing case-sensitive behavior.
