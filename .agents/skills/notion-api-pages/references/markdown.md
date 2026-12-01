# Markdown payloads

Save the JSON body to a temporary file or pipe it to the client. Substitute the resolved IDs and actual content. This example creates a child page under an existing ordinary page.

```json
{
  "parent": {"type": "page_id", "page_id": "PARENT_PAGE_ID"},
  "properties": {"title": {"title": [{"type": "text", "text": {"content": "Meeting notes"}}]}},
  "markdown_version": "v2",
  "markdown": "## Decisions\n\n- Approve the launch checklist."
}
```

Send via `python3 "$NOTION" request POST /pages --json create.json`. In a create payload, choose `markdown` or block `children`. Supply the title explicitly for predictable results. For a database row, use a `data_source_id` parent and property values matching its schema. [Working with Markdown content](https://developers.notion.com/guides/data-apis/working-with-markdown-content)

For a targeted edit, get the current page Markdown in v2, pick a unique exact span and send the following via `python3 "$NOTION" request PATCH "/pages/$PAGE_ID/markdown" --json edit.json`.

```json
{
  "markdown_version": "v2",
  "type": "update_content",
  "update_content": {
    "content_updates": [{"old_str": "- Draft the checklist.", "new_str": "- Approve the checklist."}]
  }
}
```

To append a section, use the same endpoint with this body.

```json
{
  "markdown_version": "v2",
  "type": "insert_content",
  "insert_content": {"content": "## Follow-up\n\nReview the checklist.", "position": {"type": "end"}}
}
```

- Insertions support `start`, `end`, `before_content`, and `after_content`. The last two use a unique `anchor` starting at a block boundary in v2.
- For a requested full replacement, use `type: "replace_content"` and `replace_content: {"new_str": "..."}`. Retain child pages and databases unless the user requests their removal. `allow_deleting_content` is off by default.
- Scan `warnings` in synchronous responses. A batch can apply matching edits and report missed edits together. For a large write, use `allow_async: true` and poll GET `/async_tasks/{id}` after the returned `poll_after_seconds`; confirm terminal status and read back the result. [Update Markdown](https://developers.notion.com/reference/update-page-markdown) · [Async writes](https://developers.notion.com/guides/data-apis/working-with-markdown-content#running-large-markdown-writes-asynchronously)
