# Connect to Notion

Create an internal connection for one workspace in the [Notion Developer portal](https://www.notion.so/profile/integrations). Enable the capabilities the workflow needs (read, insert, update, or comments). On the target page or database in Notion, open the menu and add the connection under **Connections**. Related databases may need to be shared separately. A personal access token is also accepted if the workflow should act with the creating user's permissions. [Authorization](https://developers.notion.com/guides/authorization/overview) · [Capabilities](https://developers.notion.com/reference/capabilities)

Pass the secret to the process that launches Codex through your local secret manager, or enter it interactively in Bash and launch Codex from that shell.

```sh
read -rsp 'Notion token: ' NOTION_TOKEN
printf '\n'
export NOTION_TOKEN
codex
```

Keep the token out of chat, command arguments, and project files. If the client reports that the variable is missing, check whether the running Codex process inherited it. GET `/users/me` checks the token. GET on a known, shared page verifies content access.

| Response | What to check |
| --- | --- |
| 400 | API version, parent type, property names and types, payload limits. |
| 401 | Credential validity and the launching shell's environment. |
| 403 | Required capability and workspace policy. |
| 404 | Object ID/type and whether the connection can access the page or database. |
| 429 | The client retries rate limits twice using `Retry-After`. If it persists, reduce request volume and honor the remaining delay shown in the error. |
| Timeout, 409 or 5xx on a write | Read back the target to determine whether the change took effect before sending another request. |

Use the documented request limits when batching. The client makes pagination requests sequentially and preserves an incomplete query status. [Status codes](https://developers.notion.com/reference/status-codes) · [Request limits](https://developers.notion.com/reference/request-limits) · [Pagination](https://developers.notion.com/reference/pagination)
