---
'@cloudflare/flagship-python': minor
---

Support the condition-level `case_sensitive` flag in local evaluation. A non-logical condition (including one inside nested AND/OR clauses) with `case_sensitive: false` compares `equals`, `not_equals`, `contains`, `starts_with`, `ends_with`, `in`, `not_in`, `has` and `not_has` case-insensitively using `str.lower()`, but only between two strings (element by element for array operators). Other pairs are still converted to strings and compared without case folding. Other conditions in the same rule are unaffected, ordering operators and rollout bucketing ignore the field, and a rule-level `case_sensitive` is not honoured. An absent or `true` value keeps the existing case-sensitive behavior.
