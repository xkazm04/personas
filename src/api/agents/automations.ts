import { invokeWithTimeout as invoke } from "@/lib/tauriInvoke";
import type { GitHubRepo } from "@/lib/bindings/GitHubRepo";

export type { GitHubRepo } from "@/lib/bindings/GitHubRepo";

// GitHub Platform API. The persona-automation authoring surface this file
// once served is retired; the repository list stays because the dev-tools
// registry wiring (RegistryWiring.tsx) reads it.

export const githubListRepos = (credentialId: string) =>
  invoke<GitHubRepo[]>("github_list_repos", { credentialId });
