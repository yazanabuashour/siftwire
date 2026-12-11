import policy from "@yazanabuashour/oxlint-config"
import { defineConfig } from "oxlint"

export default defineConfig({
  extends: [policy],
  ignorePatterns: ["target"],
})
