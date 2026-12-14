---
'@cloudflare/flagship-rust': minor
---

Local evaluation honours the rule-level `case_sensitive` field. When a rule sets `case_sensitive: false`, every condition in that rule, including nested AND/OR groups, compares case-insensitively for `equals`, `not_equals`, `contains`, `starts_with`, `ends_with`, `in`, `not_in`, `has` and `not_has`, by lowercasing both sides. Ordering operators and rollout bucketing are unaffected. A missing or non-`false` value keeps case-sensitive matching.
