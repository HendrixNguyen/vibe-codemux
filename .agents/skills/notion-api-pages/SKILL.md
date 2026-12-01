---
name: notion-api-pages
description: Read, create, edit, or organize Notion pages through the REST API. Use for Notion Markdown, page properties, blocks, comments, and moving content to Trash or restoring it.
---

# Notion pages

Use the client from the sibling [notion-api skill](../notion-api/SKILL.md). Set `NOTION` to the absolute path to `../notion-api/scripts/notion.py`, resolved from this skill directory. Resolve URLs to IDs and confirm the intended page or parent when needed.

```sh
python3 "$NOTION" request GET "/pages/$PAGE_ID"
python3 "$NOTION" request GET "/pages/$PAGE_ID/markdown?markdown_version=v2"
```

- Read page metadata for its title, parent, properties, or URL. Read Markdown for its body. Inspect `truncated` and `unknown_block_ids`; fetch those IDs through the same Markdown endpoint when relevant. If an unknown ID returns 404, report the coverage gap. For nesting, block IDs, and precise structured edits, read [Blocks and comments](references/blocks-comments.md).
- Use Markdown v2 for ordinary document writing. Read [Markdown payloads](references/markdown.md) for page creation, targeted edits and appends. Preserve existing content by choosing the smallest operation that satisfies the request. Inspect write warnings and verify the affected content before reporting success.
- Use `PATCH /pages/{page_id}` with `properties` for metadata updates. For a database row, inspect the data source schema using [notion-api-databases](../notion-api-databases/SKILL.md). Use `POST /pages/{page_id}/move` with the destination `parent` for a move. Use `{"in_trash":true}` or `{"in_trash":false}` on a page PATCH for Trash or restore. [Page metadata updates](https://developers.notion.com/reference/patch-page) · [Move a page](https://developers.notion.com/reference/move-page)
- If a write times out or returns 409 or 5xx, inspect the target before retrying. For a create, check the intended parent for the newly created item. For an append or comment, check the exact content and location.
