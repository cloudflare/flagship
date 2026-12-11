---
'@cloudflare/flagship': minor
---

Add opt-in `publicEvaluations` mode for auth-less evaluation of flags marked `public: true`. It sends no credentials, calls the public routes (`https://api.cloudflare.com/client/v4/accounts/{accountId}/flagship/apps/{appId}/public/evaluate` by default), maps a 401 to `FLAG_NOT_FOUND`, and in `FlagshipClientProvider` treats a bulk 401 as "no public flags". It cannot be combined with `authToken`, `localEvaluation` or `binding`.
