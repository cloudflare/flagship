---
'@cloudflare/flagship-python': patch
---

Send evaluation context in GET requests with the same values as JSON requests. Floats now use JavaScript number formatting, so `10.0` is sent as `10` instead of `10.0`, and members of `str` and `int` enums are sent as their underlying value instead of `Plan.PRO`. Previously, such attributes could fail to match targeting rules in remote evaluation.
