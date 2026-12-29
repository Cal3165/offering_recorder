<script lang="ts">
  import { importDonorsCsv } from "./api";
  import type { CsvImportSummary } from "./types";

  let csv = $state("");
  let imported = $state({ csv: "", basis: "" });
  let summary = $state<CsvImportSummary | null>(null);
  let error = $state("");
  let busy = $state(false);
  // Per-batch lawful-basis choice (plan Phase 6.3): one basis for the whole
  // batch, chosen explicitly. "" means "Not recorded" — rows import with no
  // basis and must be completed per donor.
  let basis = $state("");

  const template = `first_name,last_name,preferred_name,address_line1,address_line2,address_line3,postcode,email,phone
John,Smith,,10 High Street,,,AB1 2CD,john.smith@example.com,
Jane,Doe,Jane,,,,"AB2 3EF",jane.doe@example.com,01234 567890`;

  function useTemplate() {
    csv = template;
  }

  async function runImport() {
    error = "";
    summary = null;
    if (!csv.trim()) {
      error = "Paste CSV data to import.";
      return;
    }
    busy = true;
    try {
      imported = { csv, basis };
      summary = await importDonorsCsv(imported.csv, imported.basis || null);
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
    }
  }

  async function confirmDistinct(row: number) {
    if (busy || !summary) return;
    const index = summary.rows.findIndex(r => r.row === row && r.status === "NeedsReview");
    if (index < 0) return;
    busy = true;
    error = "";
    try {
      const result = await importDonorsCsv(imported.csv, imported.basis || null, row);
      summary.rows[index] = result.rows[0];
      summary.needs_review -= 1;
      summary.created += result.created;
      summary.duplicates += result.duplicates;
      summary.errors += result.errors;
      if (result.created) summary.basis_note = imported.basis
        ? `Imported donors use the batch basis ${imported.basis}. Review it for each donor.`
        : "Imported donors have no recorded lawful basis. Complete it for each donor.";
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
    }
  }
</script>

<div class="card">
  <h1>Migration</h1>
  <p class="muted">
    Bulk-import donors from a spreadsheet exported as CSV. The first row must be a header; the first-name and
    last-name columns are required (aliases such as <code>forename</code>/<code>surname</code> are recognised).
    Identical profiles are skipped. Review possible matches below and confirm a row only if it belongs to a different person.
    Choose one lawful basis for the whole batch — or leave "Not recorded" and complete each donor's basis afterwards.
  </p>
  <div class="row">
    <button class="secondary" onclick={useTemplate}>Insert sample template</button>
    <label>
      Lawful basis for this batch
      <select value={basis} onchange={(event) => basis = event.currentTarget.value} aria-label="Lawful basis for this batch">
        <option value="">Not recorded (complete per donor later)</option>
        <option value="Consent">Consent</option>
        <option value="Contract">Contract</option>
        <option value="Legal obligation">Legal obligation</option>
        <option value="Legitimate interest">Legitimate interest</option>
      </select>
    </label>
    <button onclick={runImport} disabled={busy}>{busy ? "Importing…" : "Import donors"}</button>
  </div>
  <textarea
    bind:value={csv}
    rows="10"
    style="width:100%; font-family:monospace;"
    placeholder="first_name,last_name,preferred_name,address_line1,address_line2,address_line3,postcode,email,phone"
  ></textarea>
  {#if error}<div class="error">{error}</div>{/if}
</div>

{#if summary}
  <div class="card">
    <h2>Import summary</h2>
    {#if summary.basis_note}<p class="warn">⚠ {summary.basis_note}</p>{/if}
    <div class="row">
      <span class="badge">Created: {summary.created}</span>
      <span class="badge error-badge">Duplicates skipped: {summary.duplicates}</span>
      <span class="badge">Needs review: {summary.needs_review}</span>
      <span class="badge error-badge">Errors: {summary.errors}</span>
    </div>
    {#if summary.rows.length > 0}
      <div class="table-scroll">
      <table>
        <caption class="sr-only">CSV import row results</caption>
        <thead><tr><th scope="col">Row</th><th scope="col">Name</th><th scope="col">Status</th><th scope="col">Detail</th></tr></thead>
        <tbody>
          {#each summary.rows as r (r.row)}
            <tr>
              <td>{r.row}</td>
              <td>{r.name}</td>
              <td>{r.status}</td>
              <td class="muted">{r.message ?? ""}
                {#if r.status === "NeedsReview"}
                  <button disabled={busy || csv !== imported.csv || basis !== imported.basis} onclick={() => confirmDistinct(r.row)}>Import row {r.row} as a separate donor</button>
                {/if}
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
      </div>
    {/if}
  </div>
{/if}