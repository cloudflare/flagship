import { execFileSync, spawnSync } from 'node:child_process';
import { appendFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

const SDKS = ['typescript', 'python', 'go', 'rust', 'dotnet'] as const;
const RELEASE_COMMIT_SUBJECT = 'chore(release): version SDK packages';
const RELEASE_COMMIT_PATTERN = `^${RELEASE_COMMIT_SUBJECT}`;
// Python 0.4.0 was published to PyPI from this canonical release. Until the
// first Python SDK tag is pushed, keep this baseline even across failed releases.
const PYTHON_INITIAL_BASELINE = '@cloudflare/flagship@0.4.0';
// The last canonical release before the Rust SDK existed. Until the first Rust
// SDK tag is pushed, keep this baseline even across failed releases.
const RUST_INITIAL_BASELINE = '@cloudflare/flagship@0.6.0';
type Sdk = (typeof SDKS)[number];
export type SdkChanges = Record<Sdk, boolean>;
const NO_CHANGES: SdkChanges = { typescript: false, python: false, go: false, rust: false, dotnet: false };

export function classifySdkChanges(paths: Array<string>): SdkChanges {
	const relative = (sdk: Sdk): Array<string> =>
		paths.filter((path) => path.startsWith(`sdks/${sdk}/`)).map((path) => path.slice(`sdks/${sdk}/`.length));
	const typescript = relative('typescript');
	const python = relative('python');
	const go = relative('go');
	const dotnet = relative('dotnet');
	const rust = relative('rust');

	return {
		typescript: typescript.some((path) => path.startsWith('src/') || ['package.json', 'tsconfig.json', 'tsdown.config.ts'].includes(path)),
		python: python.some((path) => path.startsWith('src/') || path === 'pyproject.toml'),
		go: go.some((path) => (!path.includes('/') && path.endsWith('.go') && !path.endsWith('_test.go')) || path === 'go.mod'),
		dotnet: dotnet.some(
			(path) =>
				path.startsWith('src/') || ['Directory.Build.props', 'Directory.Build.targets', 'global.json', 'NuGet.Config'].includes(path),
		),
		rust: rust.some((path) => path.startsWith('src/') || path === 'Cargo.toml'),
	};
}

export function detectSdkChanges(releaseCommit = 'HEAD', cwd = process.cwd()): SdkChanges {
	if (!isReleaseCommit(cwd, releaseCommit)) {
		return { ...NO_CHANGES };
	}

	const releaseParent = `${releaseCommit}^1`;
	const canonicalTag = describeTag(cwd, '@cloudflare/flagship@*', releaseParent);
	const baselines: Record<Sdk, string | undefined> = {
		typescript: canonicalTag,
		python: findSdkTag(cwd, 'sdks/python/v*', releaseParent) ?? describeTag(cwd, PYTHON_INITIAL_BASELINE, releaseParent),
		go: findSdkTag(cwd, 'sdks/go/v*', releaseParent) ?? canonicalTag,
		// No successful NuGet publication yet: retain eligibility even if releases
		// advanced while NUGET_API_KEY was absent. Do not use the canonical tag.
		dotnet: findSdkTag(cwd, 'sdks/dotnet/v*', releaseParent),
		rust: findSdkTag(cwd, 'sdks/rust/v*', releaseParent) ?? findSdkTag(cwd, RUST_INITIAL_BASELINE, releaseParent) ?? canonicalTag,
	};

	return Object.fromEntries(
		SDKS.map((sdk) => {
			const baseline = baselines[sdk];
			const paths = baseline
				? changedPaths(cwd, baseline, releaseParent)
				: git(cwd, 'ls-tree', '-r', '--name-only', releaseParent, '--', `sdks/${sdk}/`).split('\n');
			return [sdk, classifySdkChanges(paths)[sdk]];
		}),
	) as SdkChanges;
}

type ChangesetCommand = ['changeset', 'publish' | 'git-tag'];

export function publishCommands(changes: SdkChanges): Array<ChangesetCommand> {
	if (changes.typescript) {
		return [
			['changeset', 'publish'],
			['changeset', 'git-tag'],
		];
	}
	if (changes.python || changes.go || changes.rust || changes.dotnet) {
		return [['changeset', 'git-tag']];
	}
	return [];
}

/**
 * Reports whether a commit merged the release PR. `has_changesets == false` holds
 * for every push to `main` with an empty changeset queue, so without this gate an
 * ordinary push would publish an unbumped version and stamp an SDK tag on a
 * non-release commit, poisoning the baseline for later changes.
 *
 * Squash merges and direct pushes carry the subject; merge commits carry it on the
 * second parent.
 */
function isReleaseCommit(cwd: string, commit: string): boolean {
	const subjects = [subject(cwd, commit)];
	if (revisionExists(cwd, `${commit}^2`)) {
		subjects.push(subject(cwd, `${commit}^2`));
	}

	return subjects.some((value) => value.startsWith(RELEASE_COMMIT_SUBJECT));
}

function subject(cwd: string, commit: string): string {
	return git(cwd, 'log', '-1', '--format=%s', commit);
}

function revisionExists(cwd: string, revision: string): boolean {
	try {
		git(cwd, 'rev-parse', '--verify', '--quiet', `${revision}^{commit}`);
		return true;
	} catch {
		return false;
	}
}

/**
 * Collects the files touched between two commits, skipping the mechanical version
 * bumps produced by `.github/changeset-version.ts`. An SDK that is skipped by one
 * release keeps a stale baseline tag, so later windows span earlier release commits
 * and would otherwise republish on generated churn alone.
 *
 * The pattern must match the `commit` input of `changesets/action` in `release.yml`.
 * This is a union of per-commit changes rather than a net diff, so a change that is
 * later reverted still counts — deliberately conservative.
 */
function changedPaths(cwd: string, base: string, head: string): Array<string> {
	const output = git(cwd, 'log', '--format=', '--name-only', '--invert-grep', '--grep', RELEASE_COMMIT_PATTERN, `${base}..${head}`);
	return [...new Set(output.split('\n').filter(Boolean))];
}

function git(cwd: string, ...args: Array<string>): string {
	return execFileSync('git', args, { cwd, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim();
}

function describeTag(cwd: string, pattern: string, commit: string): string {
	return git(cwd, 'describe', '--first-parent', '--tags', '--match', pattern, '--exclude', '*-*', '--abbrev=0', commit);
}

function findSdkTag(cwd: string, pattern: string, commit: string): string | undefined {
	try {
		return describeTag(cwd, pattern, commit);
	} catch {
		return undefined;
	}
}

function writeChanges(changes: SdkChanges): void {
	const lines = [...SDKS.map((sdk) => `${sdk}=${changes[sdk]}`), `any=${Object.values(changes).some(Boolean)}`];
	const output = process.env.GITHUB_OUTPUT;

	if (output) {
		appendFileSync(output, `${lines.join('\n')}\n`);
	}
	console.log(lines.join('\n'));
}

function publish(): void {
	const changes = Object.fromEntries(SDKS.map((sdk) => [sdk, process.env[`${sdk.toUpperCase()}_SDK_CHANGED`] === 'true'])) as SdkChanges;
	const commands = publishCommands(changes);

	if (commands.length === 0) {
		console.log('No SDK source changes detected; skipping release.');
		return;
	}

	if (!changes.typescript) {
		console.log('TypeScript SDK unchanged; creating the canonical release tag without publishing to npm.');
	}
	for (const command of commands) {
		const result = spawnSync('pnpm', command, { stdio: 'inherit' });
		if (result.error) {
			throw result.error;
		}
		if (result.status !== 0) {
			process.exit(result.status ?? 1);
		}
	}
}

async function main(): Promise<void> {
	switch (process.argv[2]) {
		case 'detect':
			writeChanges(detectSdkChanges(process.env.GITHUB_SHA));
			break;
		case 'publish':
			publish();
			break;
		default:
			throw new Error('Expected mode: detect or publish');
	}
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
	await main();
}
