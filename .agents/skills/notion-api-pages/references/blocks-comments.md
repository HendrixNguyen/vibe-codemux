# Blocks and comments

Use `GET /blocks/{id}` for a block and `GET /blocks/{id}/children` with `--all` to list its children. When a full tree is needed, repeat the list call for each relevant block with `has_children: true`. `child_page` and `child_database` can mark separately navigable content. Fetch them when the request includes those targets. [List block children](https://developers.notion.com/reference/get-block-children)

Append blocks using `PATCH /blocks/{id}/children` and a `children` array. Use batches of at most 100 child blocks. In API version `2026-03-11`, use `position: {"type":"start"}`, `position: {"type":"end"}`, or `position: {"type":"after_block","after_block":{"id":"BLOCK_ID"}}`. Use `PATCH /blocks/{id}` with the block-type payload to edit an existing block, and `DELETE /blocks/{id}` to move it to Trash. Restore with `PATCH /blocks/{id}` and `{"in_trash":false}`. [Append blocks](https://developers.notion.com/reference/patch-block-children) · [Delete block](https://developers.notion.com/reference/delete-a-block)

List comments with `GET /comments?block_id=PAGE_OR_BLOCK_ID`, following cursors as needed. To post, send `POST /comments` with exactly one target and the comment text.

```json
{
  "parent": {"page_id": "PAGE_ID"},
  "rich_text": [{"type": "text", "text": {"content": "Please review the checklist."}}]
}
```

Use `parent.block_id` for a new whole-block thread or top-level `discussion_id` for a reply. Ensure the connection has the corresponding read or insert comment capability. [Working with comments](https://developers.notion.com/guides/data-apis/working-with-comments) · [Create comment](https://developers.notion.com/reference/create-a-comment)
