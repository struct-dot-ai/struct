import { rmSync } from "node:fs";
import { install, scenario } from "./scenario.mjs";
const temp = install();
try {
  for (const format of ["mjs", "cjs", "mixed"]) {
    await scenario(temp, format);
    await scenario(temp, format, { off: true });
  }
} finally {
  rmSync(temp, { recursive: true, force: true });
}
