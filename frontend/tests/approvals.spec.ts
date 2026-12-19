import { test, expect } from "@playwright/test";

/**
 * Approvals page with a mocked /api/approvals proxy (no backend needed).
 * Run like entities/crud specs: AUTH_DISABLED=true frontend on :3000.
 */

const PENDING = {
  id: "11111111-1111-4111-8111-111111111111",
  table_name: "materials",
  operation: "update",
  pk: { mat_no: "M001" },
  changes: { name: "New name" },
  before_row: { mat_no: "M001", name: "Old name", status: "active" },
  after_row: { mat_no: "M001", name: "New name", status: "active" },
  proposer: "agent-1",
  // Proposer-controlled text must render escaped, never as HTML.
  reason: "<script>alert(1)</script> rename",
  status: "pending",
  approver: null,
  error: null,
  created_at: "2026-12-19 03:53:00+00",
  expires_at: "2026-12-22 03:53:00+00",
  decided_at: null,
  applied_at: null,
};

test.describe("Approvals page", () => {
  test("lists pending, shows diff, approves after confirmation", async ({ page }) => {
    let approved = false;
    await page.route("**/api/graphql", (route) =>
      route.fulfill({ json: { data: { __schema: { types: [], queryType: { fields: [] } } } } }),
    );
    await page.route("**/api/approvals**", async (route) => {
      const url = route.request().url();
      if (url.includes("/approve")) {
        expect(route.request().headers()["x-morphis-request"]).toBe("1");
        approved = true;
        return route.fulfill({ json: { ...PENDING, status: "applied" } });
      }
      return route.fulfill({ json: approved ? [] : [PENDING] });
    });

    await page.goto("/approvals");
    await expect(page.getByRole("heading", { name: "Change approvals" })).toBeVisible();
    await expect(page.getByText("agent-1")).toBeVisible();
    // Reason is literal text; no injected script element.
    await expect(page.getByText("<script>alert(1)</script> rename")).toBeVisible();
    expect(await page.locator("script", { hasText: "alert(1)" }).count()).toBe(0);

    await page.getByText("materials").first().click();
    await expect(page.getByText("Old name")).toBeVisible();
    await expect(page.getByText("New name")).toBeVisible();

    await page.getByRole("button", { name: "Approve", exact: true }).click();
    await expect(page.getByText("Approve and apply?")).toBeVisible();
    await page.getByRole("button", { name: "Approve", exact: true }).last().click();
    await expect(page.getByText("No change requests")).toBeVisible();
    expect(approved).toBe(true);
  });

  test("shows a clear state when approvals are disabled", async ({ page }) => {
    await page.route("**/api/graphql", (route) =>
      route.fulfill({ json: { data: { __schema: { types: [], queryType: { fields: [] } } } } }),
    );
    await page.route("**/api/approvals**", (route) =>
      route.fulfill({
        status: 404,
        json: { error: "approvals are not enabled", code: "approvals_disabled" },
      }),
    );
    await page.goto("/approvals");
    await expect(page.getByText("Approvals are not enabled")).toBeVisible();
  });

  test("shows sign-in state and no data when unauthenticated", async ({ page }) => {
    await page.route("**/api/graphql", (route) =>
      route.fulfill({ json: { data: { __schema: { types: [], queryType: { fields: [] } } } } }),
    );
    await page.route("**/api/approvals**", (route) =>
      route.fulfill({
        status: 401,
        json: { error: "Unauthorized", code: "unauthenticated" },
      }),
    );
    await page.goto("/approvals");
    await expect(page.getByText("Sign-in required")).toBeVisible();
  });
});
