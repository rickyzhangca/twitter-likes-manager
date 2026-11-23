import { randomUUID } from "node:crypto";
import path from "node:path";

import type {
	ArchiveRebuildResult,
	SyncMode,
	SyncRun,
	SyncStartOptions,
	SyncState,
} from "../src/types/desktop";
import type { ArchiveStore } from "./archive-store";
import { MediaDownloader } from "./media-downloader";
import { PlaywrightSync } from "./playwright-sync";

type NormalizedSyncOptions = {
	maxTweets: number;
	mode: SyncMode;
};

type ImportSummary = {
	scannedCount: number;
	importedCount: number;
	skippedCount: number;
	mediaCount: number;
	likesResponseCount: number;
};

export class SyncService {
	readonly captureDirectory: string;
	private readonly archiveStore: ArchiveStore;
	private readonly playwrightSync: PlaywrightSync;
	private readonly mediaDownloader: MediaDownloader;
	private activeRunId: string | null = null;
	private isRebuilding = false;

	constructor(archiveStore: ArchiveStore) {
		this.archiveStore = archiveStore;
		this.captureDirectory = path.join(
			this.archiveStore.dataDirectory,
			"sync-captures",
		);
		this.playwrightSync = new PlaywrightSync({
			profileDirectory: path.join(
				this.archiveStore.dataDirectory,
				"playwright-profile",
			),
			captureDirectory: this.captureDirectory,
		});
		this.mediaDownloader = new MediaDownloader(this.archiveStore.mediaDirectory);
		// Runs left "running" by a crash or quit can't still be running now.
		this.archiveStore.markInterruptedRuns();
	}

	getSyncState(): SyncState {
		const activeRun = this.activeRunId
			? this.archiveStore.getSyncRun(this.activeRunId)
			: null;

		if (!activeRun && this.activeRunId) {
			this.activeRunId = null;
		}

		const resumableRun = activeRun
			? null
			: this.archiveStore.getLatestResumableRun();

		return {
			canStart: !activeRun && !this.isRebuilding,
			activeRun,
			resumableRun,
			recentRuns: this.archiveStore.listSyncRuns(),
		};
	}

	startSync(options?: SyncStartOptions): SyncState {
		const currentState = this.getSyncState();

		if (!currentState.canStart) {
			return currentState;
		}

		const normalizedOptions = normalizeSyncStartOptions(options);
		const limitLabel =
			normalizedOptions.maxTweets === Infinity
				? "all liked tweets"
				: `up to ${normalizedOptions.maxTweets} liked tweets`;

		const run = this.archiveStore.createSyncRun(
			createSyncRunRecord({
				id: randomUUID(),
				startedAt: new Date().toISOString(),
				phase: "launching-profile",
				message:
					normalizedOptions.mode === "incremental"
						? `Preparing an incremental sync (new likes only, ${limitLabel}).`
						: `Preparing a full sync for ${limitLabel}.`,
			}),
		);
		this.archiveStore.createSyncCheckpoint(run.id, normalizedOptions.maxTweets);

		this.activeRunId = run.id;
		console.log(`[sync] started ${normalizedOptions.mode} run ${run.id}`);
		void this.runSync(run.id, normalizedOptions);

		return this.getSyncState();
	}

	/** Downloads every missing media file, avatar, poster and card image without capturing. */
	startMediaDownload(): SyncState {
		const currentState = this.getSyncState();

		if (!currentState.canStart) {
			return currentState;
		}

		const pending = this.archiveStore.listMediaPendingDownload();

		if (pending.length === 0) {
			return currentState;
		}

		const now = new Date().toISOString();
		const run = this.archiveStore.createSyncRun(
			createSyncRunRecord({
				id: randomUUID(),
				startedAt: now,
				phase: "downloading-media",
				message: `Downloading ${pending.length} missing file${pending.length === 1 ? "" : "s"}.`,
			}),
		);
		this.archiveStore.createSyncCheckpoint(run.id, Infinity);
		this.archiveStore.updateSyncCheckpoint(run.id, {
			captureCompletedAt: now,
			importCompletedAt: now,
			resumableFromPhase: "downloading-media",
		});
		this.archiveStore.createOrRefreshMediaDownloadJobs(run.id, pending);

		this.activeRunId = run.id;
		console.log(`[sync] started media-only run ${run.id}`);
		void this.runSync(run.id, { maxTweets: Infinity, mode: "full" });

		return this.getSyncState();
	}

	resumeSync(): SyncState {
		const currentState = this.getSyncState();

		if (!currentState.canStart || !currentState.resumableRun) {
			return currentState;
		}

		const checkpoint = this.archiveStore.getSyncCheckpoint(
			currentState.resumableRun.id,
		);

		if (!checkpoint?.resumableFromPhase) {
			return currentState;
		}

		if (checkpoint.captureArtifactPath && !checkpoint.captureCompletedAt) {
			// The capture was cut off (crash or quit); import what was saved.
			this.archiveStore.updateSyncCheckpoint(currentState.resumableRun.id, {
				captureCompletedAt: new Date().toISOString(),
			});
		}

		this.activeRunId = currentState.resumableRun.id;
		this.archiveStore.updateSyncRun(currentState.resumableRun.id, {
			status: "running",
			phase: checkpoint.resumableFromPhase,
			finishedAt: null,
			message: formatResumeMessage(
				checkpoint.resumableFromPhase,
				currentState.resumableRun,
			),
		});

		console.log(`[sync] resuming run ${currentState.resumableRun.id}`);
		void this.runSync(currentState.resumableRun.id, {
			maxTweets: checkpoint.maxTweets,
			mode: "full",
		});

		return this.getSyncState();
	}

	retryFailedMediaForRun(runId: string): SyncState {
		const currentState = this.getSyncState();

		if (!currentState.canStart) {
			return currentState;
		}

		const run = this.archiveStore.getSyncRun(runId);
		const checkpoint = this.archiveStore.getSyncCheckpoint(runId);

		if (!run || !checkpoint || run.failedMediaCount === 0) {
			return currentState;
		}

		this.archiveStore.updateSyncCheckpoint(runId, {
			resumableFromPhase: "downloading-media",
			downloadCompletedAt: null,
		});
		this.archiveStore.updateSyncRun(runId, {
			status: "running",
			phase: "downloading-media",
			finishedAt: null,
			message: `Retrying ${run.failedMediaCount} failed media download${run.failedMediaCount === 1 ? "" : "s"}.`,
		});

		this.activeRunId = runId;
		console.log(`[sync] retrying failed media for run ${runId}`);
		void this.runSync(runId, { maxTweets: checkpoint.maxTweets, mode: "full" });

		return this.getSyncState();
	}

	/** Re-imports all saved captures and re-parses stored raw JSON. */
	rebuildArchive(): ArchiveRebuildResult {
		if (this.activeRunId || this.isRebuilding) {
			throw new Error("Wait for the current sync to finish before rebuilding.");
		}

		this.isRebuilding = true;

		try {
			const startedAt = Date.now();
			const result = this.archiveStore.rebuildFromCaptures(
				this.captureDirectory,
			);
			console.log(
				`[archive] rebuilt from ${result.captureCount} captures in ${Date.now() - startedAt}ms (${result.importedCount} imported, ${result.reparsedCount} re-parsed)`,
			);
			return result;
		} finally {
			this.isRebuilding = false;
		}
	}

	private async runSync(runId: string, options: NormalizedSyncOptions) {
		try {
			let checkpoint = this.archiveStore.getSyncCheckpoint(runId);

			if (!checkpoint) {
				checkpoint = this.archiveStore.createSyncCheckpoint(
					runId,
					options.maxTweets,
				);
			}

			if (!checkpoint) {
				throw new Error(`Sync checkpoint for run ${runId} could not be created`);
			}

			let importResult: ImportSummary | null = null;
			let captureNote: string | null = null;

			if (!checkpoint.captureCompletedAt) {
				const captureResult = await this.playwrightSync.run(
					{
						maxTweets: options.maxTweets,
						mode: options.mode,
						knownLikeIds:
							options.mode === "incremental"
								? this.archiveStore.listKnownLikeIds()
								: new Set(),
						onArtifactCreated: (artifactPath) => {
							this.archiveStore.updateSyncCheckpoint(runId, {
								captureArtifactPath: artifactPath,
								resumableFromPhase: "normalizing-results",
							});
						},
					},
					(progress) => {
						console.log(
							`[sync] ${runId} ${progress.phase}: ${progress.message} (${progress.scannedCount} scanned, ${progress.importedCount} imported)`,
						);
						this.archiveStore.updateSyncRun(runId, {
							status: "running",
							phase: progress.phase,
							scannedCount: progress.scannedCount,
							importedCount: progress.importedCount,
							message: progress.message,
						});
					},
				);

				if (!captureResult.artifactPath) {
					this.archiveStore.updateSyncCheckpoint(runId, {
						resumableFromPhase: null,
					});
					this.archiveStore.updateSyncRun(runId, {
						status: "completed",
						phase: captureResult.phase,
						finishedAt: new Date().toISOString(),
						scannedCount: captureResult.scannedCount,
						importedCount: captureResult.importedCount,
						message: captureResult.message,
					});
					console.log(`[sync] ${runId} completed: ${captureResult.message}`);
					return;
				}

				captureNote = captureResult.interruptedError
					? `Capture was interrupted (${captureResult.interruptedError}); imported the likes saved before that.`
					: null;
				this.archiveStore.updateSyncCheckpoint(runId, {
					captureArtifactPath: captureResult.artifactPath,
					captureCompletedAt: new Date().toISOString(),
					resumableFromPhase: "normalizing-results",
				});
			}

			const nextCheckpoint = this.archiveStore.getSyncCheckpoint(runId);

			if (!nextCheckpoint) {
				throw new Error(`Sync checkpoint for run ${runId} disappeared`);
			}

			if (!nextCheckpoint.importCompletedAt) {
				if (!nextCheckpoint.captureArtifactPath) {
					throw new Error(`Sync run ${runId} is missing a capture artifact`);
				}

				const message =
					"Normalizing captured Likes responses into the local archive.";

				console.log(`[sync] ${runId} normalizing-results: ${message}`);
				this.archiveStore.updateSyncRun(runId, {
					status: "running",
					phase: "normalizing-results",
					message,
				});

				importResult = this.archiveStore.importLikesCapture(
					nextCheckpoint.captureArtifactPath,
					options.maxTweets,
				);
				const pendingMedia = this.archiveStore.listMediaPendingDownload();
				this.archiveStore.createOrRefreshMediaDownloadJobs(runId, pendingMedia);
				this.archiveStore.updateSyncCheckpoint(runId, {
					importCompletedAt: new Date().toISOString(),
					resumableFromPhase:
						pendingMedia.length > 0 ? "downloading-media" : null,
					downloadCompletedAt:
						pendingMedia.length === 0 ? new Date().toISOString() : null,
				});
				this.archiveStore.updateSyncRun(runId, {
					status: "running",
					phase: pendingMedia.length > 0 ? "downloading-media" : "completed",
					scannedCount: importResult.scannedCount,
					importedCount: importResult.importedCount,
					message:
						pendingMedia.length > 0
							? `Downloading ${pendingMedia.length} file${pendingMedia.length === 1 ? "" : "s"} for offline archive viewing.`
							: "Import finished.",
				});
			}

			const pendingJobs = this.archiveStore.listMediaDownloadJobs(runId, [
				"pending",
				"failed",
				"downloading",
			]);

			if (pendingJobs.length > 0) {
				const total = pendingJobs.length;
				let finished = 0;
				const reportProgress = () => {
					finished += 1;

					if (finished % 25 === 0 || finished === total) {
						this.archiveStore.updateSyncRun(runId, {
							message: `Downloading files for offline viewing: ${finished}/${total}.`,
						});
					}
				};

				console.log(`[sync] ${runId} downloading-media: ${total} files`);
				this.archiveStore.updateSyncRun(runId, {
					status: "running",
					phase: "downloading-media",
					message: `Downloading ${total} file${total === 1 ? "" : "s"} for offline archive viewing.`,
				});

				await this.mediaDownloader.downloadAll(
					pendingJobs.map((job) => ({
						id: job.mediaId,
						kind: job.kind,
						remoteUrl: job.remoteUrl,
					})),
					{
						onAttemptStart: (item) => {
							this.archiveStore.markMediaDownloadStarted(runId, item.id);
						},
						onAttemptFailure: (item, _attemptCount, errorMessage) => {
							this.archiveStore.markMediaDownloadFailed(
								runId,
								item.id,
								errorMessage,
							);
						},
						onUnavailable: (item, errorMessage) => {
							this.archiveStore.markMediaDownloadUnavailable(
								runId,
								item.id,
								item.remoteUrl,
								errorMessage,
							);
						},
						onDownloadSuccess: (item, download) => {
							if (download.localPath) {
								this.archiveStore.markMediaDownloaded(
									runId,
									item.id,
									download.localPath,
									item.remoteUrl,
								);
							}
						},
						onItemFinished: reportProgress,
					},
				);
			}

			const downloadProgress = this.archiveStore.summarizeMediaDownloadJobs(runId);
			const hasRetryableMedia = Boolean(
				downloadProgress && downloadProgress.failedCount > 0,
			);
			this.archiveStore.updateSyncCheckpoint(runId, {
				resumableFromPhase: hasRetryableMedia ? "downloading-media" : null,
				downloadCompletedAt: hasRetryableMedia ? null : new Date().toISOString(),
			});

			const currentRun = this.archiveStore.getSyncRun(runId);

			if (!currentRun) {
				throw new Error(`Sync run ${runId} disappeared before completion`);
			}

			const completionMessage = [
				importResult
					? formatImportMessage(importResult, options)
					: `Archive has ${currentRun.importedCount} imported rows from this run.`,
				formatDownloadMessage(downloadProgress),
				captureNote,
			]
				.filter(Boolean)
				.join(" ");

			this.archiveStore.updateSyncRun(runId, {
				status: "completed",
				phase: "completed",
				finishedAt: new Date().toISOString(),
				message: completionMessage,
			});
			console.log(`[sync] ${runId} completed: ${completionMessage}`);
		} catch (error) {
			await this.playwrightSync.dispose().catch(() => undefined);

			const message =
				error instanceof Error ? error.message : "Unknown sync failure";
			console.error(`[sync] ${runId} failed: ${message}`);

			this.archiveStore.updateSyncRun(runId, {
				status: "failed",
				phase: "failed",
				finishedAt: new Date().toISOString(),
				message,
			});
		} finally {
			console.log(`[sync] finished run ${runId}`);
			this.activeRunId = null;
		}
	}
}

function createSyncRunRecord({
	id,
	startedAt,
	phase,
	message,
}: {
	id: string;
	startedAt: string;
	phase: SyncRun["phase"];
	message: string;
}): SyncRun {
	return {
		id,
		status: "running",
		phase,
		source: "manual",
		startedAt,
		finishedAt: null,
		scannedCount: 0,
		importedCount: 0,
		message,
		hasResumableCheckpoint: false,
		resumableFromPhase: null,
		failedMediaCount: 0,
		retryableMediaCount: 0,
		downloadProgress: null,
	};
}

function formatImportMessage(
	importResult: ImportSummary,
	options: NormalizedSyncOptions,
) {
	const limitLabel =
		options.maxTweets === Infinity ? "no limit" : `limit ${options.maxTweets}`;
	const skipped =
		importResult.skippedCount > 0
			? ` Skipped ${importResult.skippedCount} you had removed from the archive.`
			: "";

	return `Imported ${importResult.scannedCount} liked tweet${importResult.scannedCount === 1 ? "" : "s"} (${options.mode}, ${limitLabel}) from ${importResult.likesResponseCount} Likes response${importResult.likesResponseCount === 1 ? "" : "s"}.${skipped}`;
}

function formatDownloadMessage(
	progress: ReturnType<ArchiveStore["summarizeMediaDownloadJobs"]>,
) {
	if (!progress) {
		return "No new files to download.";
	}

	if (progress.failedCount === 0) {
		return `Downloaded ${progress.completedCount} file${progress.completedCount === 1 ? "" : "s"} for offline viewing.`;
	}

	return `Downloaded ${progress.completedCount} file${progress.completedCount === 1 ? "" : "s"}; ${progress.failedCount} still need retry.`;
}

function formatResumeMessage(phase: SyncRun["phase"], run: SyncRun) {
	if (phase === "normalizing-results") {
		return "Resuming the import step from the saved Likes capture artifact.";
	}

	if (phase === "downloading-media") {
		return run.failedMediaCount > 0
			? `Resuming ${run.failedMediaCount} failed media download${run.failedMediaCount === 1 ? "" : "s"}.`
			: "Resuming offline media downloads from the saved checkpoint.";
	}

	return "Resuming the saved sync checkpoint.";
}

function normalizeSyncStartOptions(
	options?: SyncStartOptions,
): NormalizedSyncOptions {
	const mode: SyncMode = options?.mode === "full" ? "full" : "incremental";
	const requestedLimit = options?.maxTweets;

	if (requestedLimit === Infinity) {
		return { maxTweets: Infinity, mode };
	}

	const maxTweets =
		typeof requestedLimit === "number" && Number.isFinite(requestedLimit)
			? Math.max(1, Math.trunc(requestedLimit))
			: 200;

	return { maxTweets, mode };
}
