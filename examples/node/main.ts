import { Client } from "youdahedb";

async function main() {
  // YDB_DESKTOP=1 uses the desktop app's server and login
  const db = process.env.YDB_DESKTOP
    ? Client.desktop()
    : new Client({ port: Number(process.env.YDB_PORT || 7878) });
  try {
    await db.sql(
      "CREATE TABLE IF NOT EXISTS people (id TEXT PRIMARY KEY, name TEXT, age INTEGER)",
    );
    await db.upsert("people", "ada", { name: "Ada", age: 32 });
    const result = await db.sql<{ name: string; age: number }>(
      "SELECT name, age FROM people WHERE age >= ? ORDER BY age DESC LIMIT 10",
      [18],
    );
    console.log(result.rows);
  } finally {
    db.close();
  }
}
main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
