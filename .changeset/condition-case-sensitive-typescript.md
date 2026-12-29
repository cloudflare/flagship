---
'@cloudflare/flagship': minor
---

Support the condition-level `case_sensitive` field in local evaluation. When a non-logical condition (including one inside nested AND/OR `clauses`) sets `case_sensitive: false`, it compares `equals`, `not_equals`, `contains`, `starts_with`, `ends_with`, `in`, `not_in`, `has` and `not_has` case-insensitively using `toLowerCase()`, but only when both the context value and the condition value are strings. Numbers and booleans compare without case folding. Other conditions in the same rule are unaffected, ordering operators and rollout bucketing ignore the field, and a rule-level `case_sensitive` is not honoured. Absent or `true` keeps the existing case-sensitive behavior.
