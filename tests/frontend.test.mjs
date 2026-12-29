import { afterEach, expect, mock, test } from "bun:test";
import { compile } from "svelte/compiler";
import { Window } from "happy-dom";
import { taxYearFor } from "../src/lib/types.ts";

// Compile the same Svelte components as the app and dispatch DOM events through
// their bindings. Only the Tauri process boundary is replaced.
const browser = new Window({ url: "http://localhost/" });
for (const key of ["window", "document", "Node", "NodeFilter", "Text", "Comment", "Element", "HTMLElement", "HTMLInputElement", "HTMLMediaElement", "HTMLSelectElement", "HTMLTextAreaElement", "HTMLButtonElement", "HTMLFormElement", "Event", "KeyboardEvent", "MutationObserver", "localStorage"]) {
  globalThis[key] = browser[key];
}
Bun.plugin({
  name: "svelte-test",
  setup(build) {
    build.onLoad({ filter: /\.svelte$/ }, async ({ path }) => {
      const result = compile(await Bun.file(path).text(), { filename: path, generate: "client" });
      return { contents: result.js.code, loader: "js" };
    });
  },
});
let handlers = {};
const calls = [];
mock.module("@tauri-apps/api/core", () => ({
  invoke: async (cmd, args) => {
    calls.push({ cmd, args });
    if (!Object.hasOwn(handlers, cmd)) throw new Error(`Unexpected command ${cmd}`);
    return typeof handlers[cmd] === "function" ? handlers[cmd](args) : handlers[cmd];
  },
}));

const { mount, unmount, tick } = await import("svelte");
const { default: DonationForm } = await import("../src/lib/offering-entry/DonationForm.svelte");
const { default: Backups } = await import("../src/lib/Backups.svelte");
const { default: OfferingEntry } = await import("../src/lib/OfferingEntry.svelte");
let app;
async function render(component, props = {}) {
  app = mount(component, { target: document.body, props });
  await settle();
}
async function settle() {
  await Bun.sleep(0);
  await tick();
}
afterEach(async () => {
  if (app) await unmount(app);
  app = null;
  document.body.replaceChildren();
  handlers = {};
  calls.length = 0;
});
const find = (selector) => document.querySelector(selector);
const button = (label) => [...document.querySelectorAll("button")].findLast((b) => b.textContent.trim() === label);
const user = (role) => ({ id: "user", roles: { roles: [role] } });
async function change(element, value, event = "input") {
  element.value = value;
  element.dispatchEvent(new Event(event, { bubbles: true }));
  await tick();
}
const enter = (element) => element.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));

test("Enter submits the active cash cell with the committed counts and rejects invalid input", async () => {
  const submitted = [];
  await render(DonationForm, {
    donors: [], offering: null, cashCounts: {}, donationBreakdown: {}, remainingCash: 0,
    onEnsureDonors: () => {}, onSubmit: async (payload) => { submitted.push(payload); return true; },
  });
  button("Anonymous").click();
  await tick();
  const five = find('[aria-label="£5 count"]');
  const ten = find('[aria-label="£10 count"]');
  await change(five, "1");
  five.dispatchEvent(new Event("blur"));
  await change(ten, "2.5");
  enter(ten);
  await tick();
  expect(submitted).toHaveLength(0);
  expect(find('[role="alert"]').textContent).toContain("Invalid count");
  await change(ten, "2");
  enter(ten);
  await tick();
  expect(submitted).toHaveLength(1);
  expect(submitted[0].amount_pence).toBe(2500);
  expect(submitted[0].cash_denominations.counts).toEqual({ Note500p: 1, Note1000p: 2 });
});

for (const passphrase of ["", "   ", "\u0085", " pass phrase "]) {
  test(`backup acknowledgement for ${JSON.stringify(passphrase)} and encryption result from storage`, async () => {
    const blank = passphrase !== " pass phrase ";
    handlers = { list_backups: [], create_backup: { encryption_enabled: false, size_bytes: 1024 } };
    await render(Backups);
    button("Create backup").click();
    await tick();
    await change(find("#backup-passphrase"), passphrase);
    await change(find("#backup-passphrase-confirm"), passphrase);
    const ack = find('input[type=checkbox]');
    expect(!!ack).toBe(blank);
    expect(button("Create backup").disabled).toBe(blank);
    if (ack) {
      ack.click();
      await tick();
    }
    button("Create backup").click();
    await settle();
    expect(calls.find((c) => c.cmd === "create_backup")?.args).toEqual({ passphrase });
    expect(find(".ok").textContent).toContain("— unencrypted");
  });
}

function draft(id) {
  return {
    id, meeting_id: "meeting", offering_number: id.toUpperCase(), status: "Draft",
    attendance: 10, cash_denominations: { counts: {} }, donations: [], created_at: new Date().toISOString(),
  };
}

function offeringCommands(...offerings) {
  return {
    list_meetings: [{ id: "meeting", name: "Sunday", time_of_day: "10:30" }],
    list_offerings: offerings,
    get_offering: ({ offering_id }) => offerings.find((o) => o.id === offering_id),
    list_amendments: [], validate_offering: [], gasds_for_offering: null,
  };
}

test("switching drafts waits for the original cash snapshot, preserving a failed save until retry", async () => {
  const drafts = [draft("first"), draft("second")];
  const pending = Promise.withResolvers();
  handlers = { ...offeringCommands(...drafts), set_cash_denominations: () => pending.promise };
  await render(OfferingEntry, { user: user("Counter") });
  const note = find('[aria-label="£10 count"]');
  await change(note, "3");
  note.dispatchEvent(new Event("blur"));
  const picker = find("#offering-select");
  await change(picker, "first", "change");
  expect(calls.at(-1)).toEqual({
    cmd: "set_cash_denominations", args: { offering_id: "second", denominations: { counts: { Note1000p: 3 } } },
  });
  expect(find("h2").textContent).toContain("SECOND");
  pending.reject(new Error("disk unavailable"));
  await settle();
  expect(picker.value).toBe("second");
  expect(note.value).toBe("3");
  expect(find(".error").textContent).toContain("disk unavailable");
  handlers.set_cash_denominations = drafts[1];
  await change(picker, "first", "change");
  await settle();
  expect(find("h2").textContent).toContain("FIRST");
  const writes = calls.filter((c) => c.cmd === "set_cash_denominations");
  expect(writes).toHaveLength(2);
  expect(writes[1]).toEqual(writes[0]);
});

test("a newer edit made during a cash save is flushed before leaving the draft", async () => {
  const drafts = [draft("first"), draft("second")];
  const pending = Promise.withResolvers();
  handlers = { ...offeringCommands(...drafts), set_cash_denominations: () => pending.promise };
  await render(OfferingEntry, { user: user("Counter") });
  const note = find('[aria-label="£50 count"]');
  await change(note, "1");
  enter(note);
  await tick();
  await change(note, "2");
  note.dispatchEvent(new Event("blur"));
  await change(find("#offering-select"), "first", "change");
  pending.resolve(drafts[1]);
  await settle();
  expect(find("h2").textContent).toContain("FIRST");
  expect(calls.filter((c) => c.cmd === "set_cash_denominations").map((c) => c.args))
    .toEqual([1, 2].map((count) => ({ offering_id: "second", denominations: { counts: { Note5000p: count } } })));
});

test("invalid attendance cannot create a draft and a failed initial save shows the newly created draft", async () => {
  handlers = {
    ...offeringCommands(draft("old")),
    create_offering: { ...draft("new"), attendance: null },
    set_attendance: () => { throw new Error("attendance failed"); },
    list_active_donors: [],
    add_donation: {},
  };
  await render(OfferingEntry, { user: user("Counter") });
  button("Start new collection").click();
  await tick();
  await change(find("#start-attendance"), "1.5");
  button("Start collection").click();
  await settle();
  expect(calls.some((c) => c.cmd === "create_offering")).toBe(false);
  await change(find("#start-attendance"), "12");
  button("Start collection").click();
  await settle();
  expect(find("h2").textContent).toContain("NEW");
  expect(find("#offering-select").value).toBe("new");
  expect(find(".error").textContent).toContain("attendance failed");
  button("Add donation").click();
  await settle();
  button("Anonymous").click();
  await tick();
  const note = document.querySelectorAll('[aria-label="£5 count"]')[1];
  await change(note, "1");
  enter(note);
  await settle();
  expect(calls.find((c) => c.cmd === "add_donation").args.offering_id).toBe("new");
});

test("a Checker can open the checking queue and review a read-only offering without meeting labels", async () => {
  const { default: Checking } = await import("../src/lib/Checking.svelte");
  const signed = { ...draft("signed"), status: "CounterSigned", counter_signature: { user_name: "Counter" } };
  handlers = {
    ...offeringCommands(signed), list_active_offerings: [signed], list_locked_offerings: [],
    list_meetings: () => { throw new Error("labels unavailable"); },
  };
  let selected;
  await render(Checking, { onNavigate: (_, id) => { selected = id; } });
  button("Open for checking").click();
  expect(selected).toBe("signed");
  await unmount(app);
  await render(OfferingEntry, { user: user("Checker"), focusId: selected });
  expect(find("#offering-attendance").readOnly).toBe(true);
  expect(find('[aria-label="£10 count"]').disabled).toBe(true);
  expect(button("Add donation")).toBeUndefined();
  handlers.checker_sign = {};
  button("Review & sign as Checker").click();
  await settle();
  find('input[type="checkbox"]').click();
  await tick();
  button("Sign as Checker").click();
  await settle();
  expect(calls.find((c) => c.cmd === "checker_sign").args.offering_id).toBe("signed");
});

test("calendar and dashboard use 6 April as the first day of the UK tax year", async () => {
  expect(taxYearFor(new Date(2026, 3, 1))).toBe(2025);
  expect(taxYearFor(new Date(2026, 3, 5, 23, 59))).toBe(2025);
  expect(taxYearFor(new Date(2026, 3, 6))).toBe(2026);
  const { default: Dashboard } = await import("../src/lib/Dashboard.svelte");
  handlers = {
    list_meetings: [], list_active_offerings: [], list_locked_offerings: [],
    list_deposits: [], list_backups: [], recent_audit_events: [],
    gift_aid_readiness: { total_amount: { pence: 500 }, warnings: ["Deadline approaching"] },
  };
  await render(Dashboard, { user: user("GiftAid") });
  expect(calls.find((c) => c.cmd === "gift_aid_readiness").args.tax_year).toBe(taxYearFor(new Date()) - 4);
  expect(document.body.textContent).toContain("Deadline approaching");
  expect(calls.map((c) => c.cmd)).toEqual(["gift_aid_readiness"]);
});

test("readiness and draft preparation use the same selected building", async () => {
  const { default: Claims } = await import("../src/lib/Claims.svelte");
  const amount = { pence: 1000 };
  handlers = {
    list_community_buildings: [{ id: "hall", name: "Hall" }, { id: "church", name: "Church" }],
    list_gasds_claims: [],
    gasds_claim_readiness: ({ tax_year }) => ({
      tax_year, warnings: [], gift_aid_amount: amount, gasds_eligible_amount: amount,
      unbanked_cash_amount: { pence: 0 }, matching_limit: amount, claimable_amount: amount,
    }),
    prepare_gasds_claim: {},
  };
  await render(Claims, { user: user("GiftAid") });
  await change(find("#claims-method"), "CommunityBuildings", "change");
  await settle();
  expect(button("Prepare draft claim")).toBeUndefined();
  await change(find("#claims-building"), "church", "change");
  await settle();
  expect(calls.findLast((c) => c.cmd === "gasds_claim_readiness").args.community_building_id).toBe("church");
  button("Prepare draft claim").click();
  await settle();
  expect(calls.find((c) => c.cmd === "prepare_gasds_claim").args).toEqual({
    tax_year: taxYearFor(new Date()), method: "CommunityBuildings", community_building_id: "church",
  });
});

for (const role of ["GiftAid", "Admin"]) {
  test(`${role} can declare a donor while taxpayer updates require donor management`, async () => {
    const { default: Donors } = await import("../src/lib/Donors.svelte");
    const donor = {
      id: "donor", first_name: "Ann", last_name: "Test", is_active: true,
      donor_type: role === "Admin" ? "Unknown" : "Uk",
      address: { line1: "1 High Street", postcode: "SW1A 1AA" }, lawful_basis: "Consent",
    };
    handlers = {
      list_active_donors: [donor], list_declarations: [], list_declaration_amendments: [],
      donor_eligibility_summary: { has_active_declaration: false },
      update_donor: ({ input }) => ({ ...donor, donor_type: input.donor_type }),
      create_gift_aid_declaration: {},
    };
    await render(Donors, { user: user(role), focusDonorId: "donor" });
    expect(!!button("GDPR subject-access report")).toBe(role === "Admin");
    button("New declaration").click();
    await tick();
    if (role === "Admin") {
      expect(button("Create declaration").disabled).toBe(true);
      await change(find("#donor-taxpayer"), "Uk", "change");
      button("Save donor details").click();
      await settle();
      const update = calls.find((c) => c.cmd === "update_donor").args;
      expect(update.donor_id).toBe("donor");
      expect(update.input.donor_type).toBe("Uk");
      expect(update.input.lawful_basis).toBeNull();
    } else {
      expect(find("#donor-taxpayer")).toBeNull();
      expect(button("Deactivate")).toBeUndefined();
      expect(button("Save donor details")).toBeUndefined();
    }
    expect(button("Create declaration").disabled).toBe(false);
    await change(find("#decl-charity"), "Parish");
    button("Create declaration").click();
    await settle();
    expect(calls.find((c) => c.cmd === "create_gift_aid_declaration").args.donor_id).toBe("donor");
  });
}

test("leaving the entry tab waits for cash saves and keeps the draft open on failure", async () => {
  const { default: App } = await import("../src/lib/App.svelte");
  const row = draft("entry");
  handlers = {
    ...offeringCommands(row), current_user: user("Counter"), needs_bootstrap: false,
    list_active_offerings: [row], set_cash_denominations: () => { throw new Error("save failed"); },
  };
  await render(App);
  button("Offerings").click();
  await settle();
  const note = find('[aria-label="£5 count"]');
  await change(note, "2");
  note.dispatchEvent(new Event("blur"));
  button("Dashboard").click();
  await settle();
  expect(find("h1").textContent).toBe("Offering Entry");
  expect(find(".error").textContent).toContain("save failed");
  handlers.set_cash_denominations = row;
  button("Dashboard").click();
  await settle();
  expect(find("h1").textContent).toBe("Dashboard");
  expect(calls.filter((c) => c.cmd === "set_cash_denominations")).toHaveLength(2);
});

test("offering preview shows per-gift dates and no claimable estimate", async () => {
  const { default: GasdsExplainer } = await import("../src/lib/offering-entry/GasdsExplainer.svelte");
  const eligible = { pence: 2500 };
  const excluded = { pence: 0 };
  await render(GasdsExplainer, { gasds: {
    note: "Use Claims readiness for the remaining claimable amount.",
    eligible_amount: eligible, excluded_amount: excluded,
    evaluations: [{
      donation_id: "gift", date: "2019-04-06", classification: "Anonymous",
      amount: eligible, eligible_amount: eligible, excluded_amount: excluded,
      eligible: true, exclusion_reason: null,
    }],
  } });
  expect(document.body.textContent).toContain("GASDS eligibility preview");
  expect(document.body.textContent).toContain("£25.00");
  expect(document.body.textContent).toContain("Claims readiness");
  expect(document.body.textContent).not.toContain("estimate");
  button("Show gifts").click();
  await tick();
  expect(find("time").dateTime).toBe("2019-04-06");
});

test("a CSV review confirms only the selected row from the unchanged batch", async () => {
  const { default: Migration } = await import("../src/lib/Migration.svelte");
  const csv = "first_name,last_name\nAlice,Smith\nBob,Smith";
  const reviewed = { row: 2, name: "Alice Smith", status: "NeedsReview", message: "Check this row" };
  const saved = { row: 3, name: "Bob Smith", status: "Created" };
  handlers.import_donors_csv = ({ confirm_row }) => ({
    created: 1, duplicates: 0, errors: 0, needs_review: confirm_row ? 0 : 1,
    basis_note: "", rows: confirm_row ? [{ ...reviewed, status: "Created" }] : [reviewed, saved],
  });
  await render(Migration);
  const text = find("textarea");
  const basis = find("select");
  await change(text, csv);
  await change(basis, "Consent", "change");
  button("Import donors").click();
  await settle();
  const confirm = button("Import row 2 as a separate donor");
  expect(confirm.disabled).toBe(false);
  await change(text, csv + "\nAnother,Donor");
  expect(confirm.disabled).toBe(true);
  await change(text, csv);
  await change(basis, "Contract", "change");
  expect(confirm.disabled).toBe(true);
  await change(basis, "Consent", "change");
  confirm.click();
  await settle();
  expect(calls.map(c => c.args)).toEqual([
    { csv, lawful_basis: "Consent", confirm_row: null },
    { csv, lawful_basis: "Consent", confirm_row: 2 },
  ]);
  expect(document.body.textContent).toContain("Created: 2");
  expect(document.body.textContent).toContain("Needs review: 0");
  expect(document.body.textContent).toContain("Bob Smith");
});
