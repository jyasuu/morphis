# 讓 AI 安全查你的 Postgres：Morphis 1.0

> 發布介紹文草稿（未發布）。

每個團隊都在做同一件事：想讓 AI 助理查內部資料庫，又怕它查太多、改壞資料、
或把 A 客戶的資料洩給 B 客戶。常見做法是手寫一層 API 再包成 MCP server——
寫完還要自己補權限、稽核、限流。

Morphis 把這層做成設定檔。指著你的 PostgreSQL：

```bash
morphis introspect "postgres://user:pass@host/db" --out config.yaml
morphis
```

AI 助理立刻拿到型別化的 MCP 工具（`get_<table>`、`list_<table>`、
`search_<index>`），以及你寫在 config 裡的語意資訊：每張表、每個欄位是
什麼意思、範例值、常見查詢。

安全是預設值，不是加購項：

- **唯讀模式**：mutation 根本不存在於 schema，不是靠權限擋。
- **Row-level security**：JWT 身分決定能看哪些列，MCP 與 GraphQL 一致——
  租戶隔離在執行層強制，不靠 prompt 自律。
- **欄位遮罩**：`mask: hide` 讓密碼雜湊在所有介面消失；`mask: mask`
  只露出 `***`。受保護欄位也不能被拿來篩選或搜尋，避免探測。
- **護欄**：深度、複雜度、估計成本、逾時、回傳列數上限。
- **稽核日誌**：誰、透過哪個工具、查了什麼、回傳幾列，一行結構化事件。

同一個 config 也產生完整的 GraphQL CRUD API 和自動管理後台，
Elasticsearch 全文搜尋可選。單一 Rust binary，MIT 授權。

五分鐘試用：`docker compose -f docker-compose.demo.yml up --build`，
把 MCP client 連到 `http://localhost:4000/mcp`，問它「有哪些表？」
