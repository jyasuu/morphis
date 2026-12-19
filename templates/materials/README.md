# Morphis 製造業材料版

**給誰**：有材料主檔（布料/原物料、尺寸、色卡、特性）的製造業團隊，
想讓業務、採購與 AI 助理用自然語言查材料，又不開放資料庫直連。

**解決什麼**：「哪幾款材料防水？」「M001 有哪些尺寸和色卡？」這類問題
不用再開報表需求——AI 經 MCP 查，權限依角色（見 roles.md），全程稽核。

**與通用版差異**：預置 materials/sizes/colorways/material_features/
feature_attributes schema、種子資料（db/seed.sql）、產業術語 prompt 與
common_queries、角色權限範本。引擎相同，差別只在範本與語意定義。

## Demo
```bash
docker compose -f docker-compose.demo.yml up --build
# MCP client 連 http://localhost:4000/mcp，問：
# 「有哪些防水材料？」「M001 的尺寸和色卡？」
```
使用本範本設定：把 compose 的 config volume 換成
`./templates/materials/config.yaml`。

> ⚠ **安全警告**：範本的 `auth` / `mcp.auth` 預設關閉，row filter 依賴
> 請求自帶的 `X-Tenant-ID` / `X-User-ID` header——可任意偽造（缺少
> header 時 fail-closed 回零列，但偽造別人的 header 即可冒充）。
> roles.md 的「外部受限」等角色
> 宣稱只在啟用 auth（身分來自 JWT）或置於 auth-proxy / SSO 之後、
> 且 morphis 不可被直連時才成立。對外部署前務必完成其中一項。
