---
name: notion-api-databases
description: Work with Notion databases through the REST API. Resolve data sources, inspect schemas, query and filter rows, create or update records, and manage database schemas or views.
---

# Notion databases

Use the client from the sibling [notion-api skill](../notion-api/SKILL.md). Set `NOTION` to the absolute path to `../notion-api/scripts/notion.py`, resolved from this skill directory.

1. Retrieve the database container with `GET /databases/{database_id}` to obtain its `data_sources`. If several sources exist, match the requested table by name and schema. A data source search result already provides its own ID.
2. Retrieve the specific table schema using `GET /data_sources/{data_source_id}`. The data source owns its properties and rows. A database ID identifies the container. A view ID identifies a presentation.
3. Query with `POST /data_sources/{data_source_id}/query`, using schema-aware filters and sorts. For a new row, use `POST /pages` with a `data_source_id` parent. For an existing row, use `PATCH /pages/{row_page_id}` with only the requested properties.
4. Read [Query and write payloads](references/queries-writes.md) for examples, capped queries, property retrieval, and schema or view changes.

[Data source upgrade guide](https://developers.notion.com/guides/get-started/upgrade-guide-2025-09-03) · [Query data source](https://developers.notion.com/reference/query-a-data-source) · [Retrieve data source](https://developers.notion.com/reference/retrieve-a-data-source)
