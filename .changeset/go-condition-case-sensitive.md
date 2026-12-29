---
'@cloudflare/flagship-go': minor
---

Support the condition-level `case_sensitive` field in local evaluation. A non-logical condition with `case_sensitive: false` compares string operands case-insensitively for `equals`, `not_equals`, `contains`, `starts_with`, `ends_with`, `in`, `not_in`, `has` and `not_has`, but only between two strings (element by element for array operators); other pairs are still converted to strings and compared without case folding. Absent, `true` or malformed values keep the existing case-sensitive behavior. Logical AND/OR groups do not carry the field, a rule-level `case_sensitive` is ignored, and ordering operators and rollout bucketing are unaffected.
