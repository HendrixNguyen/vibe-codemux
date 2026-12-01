# Data source queries and writes

For a small filtered query, send the following body via `python3 "$NOTION" request POST "/data_sources/$SOURCE_ID/query" --json filter.json`. Update the property name, type, and option to match the retrieved table schema.

```json
{
  "filter": {"property": "Status", "status": {"equals": "In progress"}},
  "sorts": [{"timestamp": "last_edited_time", "direction": "descending"}],
  "page_size": 20
}
```

- Use `--all` when the task needs every cursor page. Inspect `request_status.type` for `incomplete`. Each query is capped at 10,000 matches; partition large reads with non-overlapping filters, deduplicate by page ID when needed, and report any incomplete parts.
- Use repeated `filter_properties` query parameters to narrow returned properties. For large relation, rollup, people, or rich-text values, retrieve the property separately via `GET /pages/{page_id}/properties/{property_id}`. When it returns a cursor list, paginate it. Use the property ID as returned by Notion, preserving existing URL encodings.
- For row creation, send the following body via `python3 "$NOTION" request POST /pages --json row.json`. Use the actual title property name and existing option names. For row updates, send only the requested `properties` object via `PATCH /pages/{row_page_id}`.

```json
{
  "parent": {"type": "data_source_id", "data_source_id": "SOURCE_ID"},
  "properties": {
    "Name": {"title": [{"type": "text", "text": {"content": "Draft launch checklist"}}]},
    "Status": {"status": {"name": "In progress"}}
  }
}
```

Use the returned row ID and URL to verify the write. For multiple creates, query for an existing record when a stable unique property is available. If a request times out or returns 409 or 5xx, reconcile the target before resubmitting. [Query data source](https://developers.notion.com/reference/query-a-data-source) · [Retrieve page property item](https://developers.notion.com/reference/retrieve-a-page-property) · [Update page](https://developers.notion.com/reference/patch-page)

For an authorized schema change, retrieve the current schema, then patch `/data_sources/{id}` with the requested property definitions. To create a database under a page, send `POST /databases` with its parent, title, and `initial_data_source.properties`, including a title property. Use the Views API when changing presentation. For example, `POST /views` with `database_id`, `data_source_id`, `name`, and `type` adds a view to a database. [Create database](https://developers.notion.com/reference/create-database) · [Update data source](https://developers.notion.com/reference/update-a-data-source) · [Create view](https://developers.notion.com/reference/create-view)
