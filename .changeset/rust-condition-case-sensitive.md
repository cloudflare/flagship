---
'@cloudflare/flagship-rust': minor
---

Support the condition-level `case_sensitive` field in local evaluation. When a non-logical condition (including one inside nested AND/OR `clauses`) sets `case_sensitive: false`, it compares `equals`, `not_equals`, `contains`, `starts_with`, `ends_with`, `in`, `not_in`, `has` and `not_has` case-insensitively using simple lowercasing, but only between two strings (element by element for array operators). Other pairs are still converted to strings and compared without case folding. Other conditions in the same rule are unaffected, ordering operators and rollout bucketing ignore the field, and a rule-level `case_sensitive` is not honoured. A missing or non-`false` value keeps case-sensitive matching.
