# 角色權限預設（材料垂直版）

以 JWT claim → header 對應（`identity_mappings`）+ row_filters + 欄位遮罩組合：

| 角色 | 看得到 | 設定 |
|------|--------|------|
| 業務 sales | 自己客戶的材料 | `row_filters: [{column: tenant_id, from_header: X-Tenant-ID}]`，token 帶 `tenant_id` claim |
| 採購 purchasing | 全部材料含成本欄位 | 部署層級設定：不加 row filter、成本欄位不遮罩。注意 `crud` 是全域設定、不是 per-role——同一部署內所有角色共用同一組 crud 開關，無法只給採購 update；要區分寫入權限請用不同部署，或用 approvals 的 `approver_roles` 管寫入 |
| 外部 external | 受限公開目錄 | `security.read_only: true` + 成本/供應商欄位 `mask: hide` + 僅 `status=active` 的 row filter 來源表 |

範例（外部版，在 config.yaml 對應欄位加上）：
```yaml
security: { read_only: true, audit_log: true }
tables:
  materials:
    row_filters:
      - column: tenant_id
        from_header: X-Tenant-ID
    columns:
      - { name: cost, type: float, mask: hide }
      - { name: supplier, type: string, mask: mask }
```
注意：row filter 在 identity 缺少對應 header 時 fail-closed（回零列，
僅明確的 `admin` role 可 bypass；見 README）。但 header 本身可偽造，
對外部署務必同時啟用 `mcp.auth` / `auth`，讓 identity 來自 JWT 而非自帶 header。
