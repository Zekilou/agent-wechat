---
"@agent-wechat/cli": minor
"@agent-wechat/desktop": minor
---

The fork's HTTP daemon limits outbound write requests across accounts and credentials. The default is 10 requests per rolling minute. Excess requests return HTTP 429 with Retry-After before dispatch. See WRITE_LIMIT.md for configuration and exclusions.
