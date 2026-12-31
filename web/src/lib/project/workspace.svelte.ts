// The story that the author plays and edits: the project files and the play session on them.

import { ProjectError, Workbench, type Diagnostic, type SourceFile } from '#lib/engine/index.ts';
import { Session } from '#lib/player/session.svelte.ts';
import { Project, same } from './project.svelte.ts';
import { saveServed, servedStory, type ServedStory } from './proposals.svelte.ts';
import { fromZip } from './store.ts';

/** The files with some files changed, added or removed (`text: null`). */
export function applyChanges(files: SourceFile[], changes: { path: string; text: string | null }[]): SourceFile[] {
	const paths = new Set(changes.map((c) => c.path));
	const changed = changes.filter((c): c is SourceFile => c.text !== null);
	return [...files.filter((f) => !paths.has(f.path)), ...changed].sort((a, b) => a.path.localeCompare(b.path));
}

export class Workspace {
	readonly project: Project;
	session = $state.raw<Session | null>(null);
	/** Problems of the files that the game could not build. The game keeps the last good build. */
	problems = $state<Diagnostic[]>([]);

	/** The last change or sync. The next one waits for it, so that a sync never brings back the files from before a save. */
	#last: Promise<unknown> = Promise.resolve();

	private constructor(project: Project) {
		this.project = project;
	}

	/** Open a story by name: its working copy, else the bundled files. */
	static async open(name: string, bundled: SourceFile[]): Promise<Workspace> {
		const ws = new Workspace(await Project.open(name, bundled));
		await ws.#start(ws.project.files);
		return ws;
	}

	/** Open the story of `loremaster serve`. Changes go into its folder. */
	static async openServed(story: ServedStory): Promise<Workspace> {
		const ws = new Workspace(Project.served(story.id, story.files));
		await ws.#start(ws.project.files);
		return ws;
	}

	#serial<T>(run: () => Promise<T>): Promise<T> {
		const next = this.#last.then(run);
		this.#last = next.catch(() => undefined);
		return next;
	}

	/** Follow the folder of `loremaster serve`: other programs can change it. The game goes on in the new files. */
	sync(): Promise<void> {
		return this.#serial(async () => {
			const p = this.project;
			const story = await servedStory();
			if (!story) p.syncProblem = 'loremaster serve does not answer';
			else if (story.id !== p.name) p.syncProblem = 'loremaster serve has another story now, reload the page';
			else if (same(story.files, p.files)) p.syncProblem = null;
			else {
				const game = await this.#build(story.files);
				if (!game) {
					p.syncProblem = `problem on disk: ${this.problems[0]?.file ?? ''} ${this.problems[0]?.message ?? ''}`;
					return;
				}
				p.files = story.files;
				p.syncProblem = null;
				this.#adopt(game);
				if (this.session) this.session.carryOver(game);
				else this.session = new Session(game);
			}
		});
	}

	/** Build the files and start a new game. Keeps the old game when the files have errors. */
	async #start(files: SourceFile[]): Promise<boolean> {
		const game = await this.#build(files);
		if (!game) return false;
		this.#adopt(game);
		this.session = new Session(game);
		return true;
	}

	#adopt(game: Workbench) {
		this.project.origins = game.origins();
		this.project.rustParts = game.rustParts();
	}

	async #build(files: SourceFile[]): Promise<Workbench | null> {
		try {
			const game = await Workbench.open(files);
			this.problems = [];
			return game;
		} catch (e) {
			if (e instanceof ProjectError) {
				this.problems = e.diagnostics;
				return null;
			}
			throw e;
		}
	}

	/**
	 * Change one file. The story is built again and the game continues in it, with its state.
	 * Returns the problems when the new text does not build; then nothing is saved.
	 */
	async change(path: string, text: string): Promise<Diagnostic[] | null> {
		return this.changeMany([{ path, text }]);
	}

	/**
	 * Change or add several files at once, for example a new room and the exit to it.
	 * A change with `text: null` removes the file.
	 */
	changeMany(changes: { path: string; text: string | null }[]): Promise<Diagnostic[] | null> {
		return this.#serial(() => this.#changeMany(changes));
	}

	async #changeMany(changes: { path: string; text: string | null }[]): Promise<Diagnostic[] | null> {
		const game = await this.#build(applyChanges(this.project.files, changes));
		if (!game) return this.problems;
		if (this.project.storage === 'server') {
			const problem = await saveServed(
				this.project.name,
				changes.map((c) => ({ ...c, base: this.project.file(c.path)?.text ?? null }))
			);
			this.project.saveProblem = problem;
			if (problem) return [{ severity: 'error', file: changes[0].path, at: '', message: `Not saved: ${problem}`, line: null, column: null }];
		}
		for (const c of changes) {
			if (c.text === null) await this.project.remove(c.path);
			else await this.project.write(c.path, c.text);
		}
		this.#adopt(game);
		this.session?.carryOver(game);
		return null;
	}

	/** Start a new game on the files now, for example after the first rooms of a new story came in. */
	async restart() {
		await this.#start(this.project.files);
	}

	/** Link a folder on disk and play the story in it. */
	async linkFolder() {
		await this.#start(await this.project.linkFolder());
	}

	/** Ask again for the folder access, after a reload of the page. */
	async reconnect() {
		const files = await this.project.reconnect();
		if (files) await this.#start(files);
	}

	async unlinkFolder() {
		await this.project.unlinkFolder();
	}

	/** Load the story from a zip archive. */
	async importZip(file: File) {
		const files = fromZip(new Uint8Array(await file.arrayBuffer()));
		// Not a story (no YAML file, only old JSON packs at most): keep the working copy as it is.
		if (!files.some((f) => !f.path.endsWith('.json'))) throw new Error('The archive has no story files.');
		const game = await this.#build(files);
		// The import replaces the story also when it does not build: the page then shows its problems
		// (for example a drifted override), and export and reset work on the imported files.
		await this.project.replaceAll(files);
		if (!game) {
			this.session = null;
			return;
		}
		this.#adopt(game);
		this.session = new Session(game);
	}

	/** Go back to the bundled example. */
	async reset() {
		await this.project.resetToBundled();
		await this.#start(this.project.files);
	}
}
