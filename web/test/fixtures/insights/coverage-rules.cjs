// The coverage rules for personal spending (CONTRACT.md §§2.2-2.3), checked on finished response bodies. The generator
// runs them on every state it writes and insights-manifest.test.mjs on every recorded body. They read only what a body
// says (ranges, rows, dates) and share no code with the builders.

const { isDeepStrictEqual } = require("node:util");

const sorted = (list) => [...list].sort();
const cents = (money) => Math.round(Number(money) * 100);
const nextDay = (day) => new Date(Date.parse(`${day}T00:00:00Z`) + 86_400_000).toISOString().slice(0, 10);
const lastDayOf = (month) => new Date(Date.UTC(Number(month.slice(0, 4)), Number(month.slice(5)), 0)).toISOString().slice(0, 10);
/** What §2.3 adds up as spending. A counted income row is no spending. */
const spending = (t) => t.counted && (t.flow === "spend" || t.flow === "refund");
const same = isDeepStrictEqual;

/** Contradictions inside one /spending/personal body. */
function personalProblems(body) {
  const out = [];
  const { coverage, transactions, summary, state, month } = body;
  const { ranges, through, accounts } = coverage;
  const bank = transactions.filter((t) => t.origin === "csv");

  ranges.forEach((r, k) => {
    if (r.from > r.to || !r.from.startsWith(month) || !r.to.startsWith(month)) out.push(`range ${r.from}..${r.to} is not inside ${month}`);
    if (k > 0 && r.from <= nextDay(ranges[k - 1].to)) out.push(`range ${r.from} is not ascending and merged`);
  });
  const prefix = ranges[0]?.from === `${month}-01` ? ranges[0].to : null;
  if (through !== prefix) out.push(`through is ${through}, the verified prefix ends ${prefix}`);

  const expectedState = prefix ? "covered" : bank.length > 0 || ranges.length > 0 ? "partial" : transactions.length > 0 ? "manual_only" : "empty";
  if (state !== expectedState) out.push(`state is ${state}, must be ${expectedState}`);

  const lastRow = sorted(bank.map((t) => t.day)).at(-1) ?? null;
  if (coverage.last_row !== lastRow) out.push(`last_row is ${coverage.last_row}, the latest bank row is ${lastRow}`);

  // A day is verified only when every contributing account has a verified period over it.
  const unverified = accounts.filter((a) => a.rows_only).map((a) => a.account);
  if (unverified.length > 0 && ranges.length > 0) out.push(`ranges are claimed although ${unverified.join(", ")} has no verified period`);
  for (const account of new Set(bank.map((t) => t.account))) {
    if (!accounts.some((a) => a.account === account)) out.push(`${account} has bank rows but is not a contributing account`);
  }

  const counted = transactions.filter(spending);
  const later = prefix ? counted.filter((t) => t.day > prefix).reduce((s, t) => s - cents(t.amount), 0) : null;
  if ((summary.later === null ? null : cents(summary.later)) !== later) out.push(`later is ${summary.later}, must be ${later === null ? null : later / 100}`);
  if ((summary.spent === null) !== (state === "empty")) out.push(`spent is ${summary.spent} in state ${state}`);
  if (summary.compared && !prefix) out.push("a comparison without a verified prefix");
  const current = body.today.local.slice(0, 7);
  const end = month === current ? body.today.local : lastDayOf(month);
  if ((summary.income !== null || summary.after_spending !== null) && !(prefix && prefix >= end)) out.push("income is stated before the month is verified");

  // §2.3: months with rows or a verified period, plus the current one; newest first.
  if (!same(body.months, sorted(new Set([...body.months, current])).reverse())) out.push(`months [${body.months}] must be distinct, newest first and hold ${current}`);
  // `ranges` holds only the days verified for every account, so with several accounts it can be empty although one of
  // them has a period in the month. Such a period is proved by the account's own prefix, and possible otherwise.
  const proved = month === current || transactions.length > 0 || ranges.length > 0 || accounts.some((a) => a.through !== null);
  const possible = proved || (accounts.length > 1 && accounts.some((a) => !a.rows_only));
  const listed = body.months.includes(month) ? possible : proved;
  if (body.months.includes(month) !== listed) out.push(`${month} is ${listed ? "missing from" : "in"} months, but has ${listed ? "" : "no "}rows, a verified period or today`);
  const known = sorted(new Set([...body.accounts, ...accounts.map((a) => a.account), ...transactions.map((t) => t.account)]));
  if (!same(body.accounts, known)) out.push(`accounts [${body.accounts}] must be [${known}]`);
  return out;
}

/** Contradictions between the bodies of one state: /sources, /today and the current month of /spending/personal. */
function stateProblems({ sources, today, personal }) {
  const out = personalProblems(personal);
  const { ranges, through, accounts } = personal.coverage;
  const month = personal.month;

  const block = today.personal;
  if (block) {
    for (const [name, mine, theirs] of [
      ["state", block.state, personal.state],
      ["through", block.through, through],
      ["spent", block.spent, personal.summary.spent],
      ["later", block.later, personal.summary.later],
    ]) {
      if (mine !== theirs) out.push(`Today's ${name} is ${mine}, Personal says ${theirs}`);
    }
    // §2.3: null = day outside verified coverage with no manual row.
    let day = block.daily.from;
    for (const value of block.daily.values) {
      const rows = personal.transactions.filter((t) => t.day === day);
      const known = ranges.some((r) => r.from <= day && day <= r.to) || rows.some((t) => t.origin === "manual");
      const expected = known ? rows.filter(spending).reduce((s, t) => s - cents(t.amount), 0) : null;
      if ((value === null ? null : cents(value)) !== expected) {
        out.push(`Today's daily value for ${day} is ${value}, must be ${expected === null ? "null: the day is not verified" : expected / 100}`);
      }
      day = nextDay(day);
    }
  }

  if (!through && today.pace?.personal) out.push("a personal pace without a verified prefix");

  const ledger = sources.sources.find((s) => s.id === "dbs_csv");
  for (const [name, list] of [["Today", today.sources], ["Personal", personal.sources]]) {
    const other = list.find((s) => s.id === "dbs_csv");
    if (!same(other, ledger)) out.push(`${name} and Sources disagree about dbs_csv`);
  }
  if (ledger.status === "not_configured") {
    if (accounts.length > 0 || ranges.length > 0 || ledger.covered_through !== null) out.push("dbs_csv is not_configured although an import exists");
  } else {
    const status = through ? "current" : "partial";
    if (ledger.status !== status || ledger.flags.includes("incomplete") !== (status === "partial")) {
      out.push(`dbs_csv is ${ledger.status} [${ledger.flags}], must be ${status}: the verified prefix ends ${through}`);
    }
    // The end of the coverage that holds the latest verified day; a month without a prefix can still have one.
    const latest = ranges.at(-1)?.to ?? sorted(accounts.map((a) => a.through).filter(Boolean)).at(-1);
    // With several verified accounts a body shows only the common days and the prefixes, so the latest day can be later.
    const several = accounts.filter((a) => !a.rows_only).length > 1;
    if (several) {
      if (latest && !(ledger.covered_through >= latest)) out.push(`dbs_csv.covered_through is ${ledger.covered_through}, but ${latest} is verified`);
    } else if (latest ? ledger.covered_through !== latest : ledger.covered_through !== null && ledger.covered_through >= `${month}-01`) {
      out.push(`dbs_csv.covered_through is ${ledger.covered_through}, the latest verified day is ${latest ?? "before this month or none"}`);
    }
  }
  const listed = sources.issues.some((i) => i.key === "import:dbs_csv");
  if (listed !== (ledger.status !== "current")) out.push(`import:dbs_csv is ${listed ? "" : "not "}an issue while dbs_csv is ${ledger.status}`);
  return out;
}

module.exports = { personalProblems, stateProblems };
