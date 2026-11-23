import { appendFileSync, mkdirSync } from "node:fs";
import path from "node:path";

import { type BrowserContext, chromium, type Page } from "playwright";

import type { SyncMode, SyncPhase } from "../src/types/desktop";
import { extractLikedTweetIds, isLikesTimelineUrl } from "./likes-import";

type SyncProgress = {
	phase: SyncPhase;
	message: string;
	scannedCount: number;
	importedCount: number;
};

type PlaywrightSyncOptions = {
	profileDirectory: string;
	captureDirectory: string;
};

type SyncCaptureOptions = {
	maxTweets: number;
	mode: SyncMode;
	/** Like ids already in the archive (incremental mode stops when it reaches them). */
	knownLikeIds: Set<string>;
	/** Called once the artifact file exists, so a crash can still import it later. */
	onArtifactCreated?: (artifactPath: string) => void;
};

type ProbeResult = {
	capturedTweetCount: number;
	newTweetCount: number;
	capturedResponseCount: number;
	artifactPath: string | null;
	stopReason: "limit" | "caught-up" | "end-of-timeline" | "max-rounds";
	interruptedError: string | null;
};

type SyncRunResult = SyncProgress & {
	artifactPath: string | null;
	interruptedError: string | null;
};

/** How many already-archived likes in a row mean an incremental sync has caught up. */
const knownLikesStreakToStop = 40;

const homeUrl = "https://x.com/home";
const loginUrl = "https://x.com/login";
const loginWaitTimeoutMs = 10 * 60 * 1000;

export class PlaywrightSync {
	private readonly profileDirectory: string;
	private readonly captureDirectory: string;
	private context: BrowserContext | null = null;
	private page: Page | null = null;

	constructor({ profileDirectory, captureDirectory }: PlaywrightSyncOptions) {
		this.profileDirectory = profileDirectory;
		this.captureDirectory = captureDirectory;
	}

	async run(
		options: SyncCaptureOptions,
		onProgress: (progress: SyncProgress) => Promise<void> | void,
	): Promise<SyncRunResult> {
		await onProgress({
			phase: "launching-profile",
			message: "Opening a persistent Chromium profile for the X login session.",
			scannedCount: 0,
			importedCount: 0,
		});

		const page = await this.getPage();

		await onProgress({
			phase: "checking-session",
			message: "Checking whether an X session is already available.",
			scannedCount: 0,
			importedCount: 0,
		});

		if (await this.hasAuthenticatedSession(page)) {
			await page.goto(await this.resolveLikesTimelineUrl(page), {
				waitUntil: "domcontentloaded",
			});
		} else {
			await page.goto(loginUrl, { waitUntil: "domcontentloaded" });

			await onProgress({
				phase: "awaiting-login",
				message:
					"Please sign in to X in the opened browser window. After login completes, the sync will continue automatically into your Likes timeline.",
				scannedCount: 0,
				importedCount: 0,
			});

			await this.waitForAuthenticatedSession(page);
			await page.goto(await this.resolveLikesTimelineUrl(page), {
				waitUntil: "domcontentloaded",
			});
		}

		await onProgress({
			phase: "capturing-likes",
			message:
				options.maxTweets === Infinity
					? "Session detected. Capturing all liked tweets from the Playwright profile."
					: `Session detected. Capturing up to ${options.maxTweets} liked tweets from the Playwright profile.`,
			scannedCount: 0,
			importedCount: 0,
		});

		const probeResult = await this.captureLikesProbe(page, options, onProgress);
		const stopLabel =
			probeResult.stopReason === "caught-up"
				? "reached likes that were already archived"
				: probeResult.stopReason === "limit"
					? "reached the sync limit"
					: probeResult.stopReason === "end-of-timeline"
						? "reached the end of the Likes timeline"
						: "hit the scroll limit";

		const result = {
			phase: "completed" as const,
			message: probeResult.interruptedError
				? `Capture was interrupted after ${probeResult.capturedTweetCount} likes (${probeResult.interruptedError}). Importing what was saved.`
				: probeResult.artifactPath
					? `Captured ${probeResult.capturedTweetCount} likes (${probeResult.newTweetCount} new) and ${stopLabel}.`
					: "Login session is ready, but no raw Likes responses were captured yet.",
			scannedCount: probeResult.capturedTweetCount,
			importedCount: 0,
			artifactPath: probeResult.artifactPath,
			interruptedError: probeResult.interruptedError,
		};

		await this.dispose().catch(() => undefined);

		return result;
	}

	async dispose() {
		this.page = null;

		if (this.context) {
			await this.context.close();
			this.context = null;
		}
	}

	private async getPage() {
		if (!this.context) {
			mkdirSync(this.profileDirectory, { recursive: true });

			this.context = await chromium.launchPersistentContext(
				this.profileDirectory,
				{
					channel: "chrome",
					headless: false,
					ignoreDefaultArgs: ["--enable-automation"],
					args: ["--disable-blink-features=AutomationControlled"],
					viewport: { width: 1440, height: 960 },
				},
			);
		}

		if (this.page && !this.page.isClosed()) {
			return this.page;
		}

		this.page = this.context.pages()[0] ?? (await this.context.newPage());
		this.attachPageDiagnostics(this.page);
		return this.page;
	}

	private async captureLikesProbe(
		page: Page,
		options: SyncCaptureOptions,
		onProgress: (progress: SyncProgress) => Promise<void> | void,
	): Promise<ProbeResult> {
		const { maxTweets, mode, knownLikeIds } = options;
		const capturedAt = new Date().toISOString();
		const seenResponseKeys = new Set<string>();
		const capturedTweetIds = new Set<string>();
		let newTweetCount = 0;
		let knownStreak = 0;
		let capturedResponseCount = 0;
		let artifactPath: string | null = null;
		let interruptedError: string | null = null;
		let stopReason: ProbeResult["stopReason"] = "max-rounds";

		const appendResponse = (url: string, status: number, body: string) => {
			if (!artifactPath) {
				const runDirectory = path.join(
					this.captureDirectory,
					capturedAt.replaceAll(":", "-"),
				);
				mkdirSync(runDirectory, { recursive: true });
				artifactPath = path.join(runDirectory, "likes-responses.jsonl");
				options.onArtifactCreated?.(artifactPath);
			}

			// One response per line, written immediately: a crash or a closed
			// window loses at most the response in flight.
			appendFileSync(
				artifactPath,
				`${JSON.stringify({ capturedAt, url, status, body })}\n`,
				"utf8",
			);
			capturedResponseCount += 1;
		};

		const responseHandler = async (
			response: Awaited<ReturnType<Page["waitForResponse"]>>,
		) => {
			if (!isLikesTimelineUrl(response.url())) {
				return;
			}

			const contentType = response.headers()["content-type"] ?? "";

			if (!contentType.includes("application/json")) {
				return;
			}

			try {
				const body = await response.text();
				const responseKey = `${response.url()}::${response.status()}::${body.length}`;

				if (seenResponseKeys.has(responseKey)) {
					return;
				}

				seenResponseKeys.add(responseKey);
				appendResponse(response.url(), response.status(), body);

				for (const tweetId of extractLikedTweetIds(body)) {
					if (capturedTweetIds.has(tweetId)) {
						continue;
					}

					capturedTweetIds.add(tweetId);

					if (knownLikeIds.has(tweetId)) {
						knownStreak += 1;
					} else {
						knownStreak = 0;
						newTweetCount += 1;
					}
				}
			} catch (error) {
				const message =
					error instanceof Error
						? error.message
						: "Unknown response read failure";
				console.error(
					`[sync] could not read likes response ${response.url()}: ${message}`,
				);
			}
		};

		page.on("response", responseHandler);

		try {
			await page.goto(await this.resolveLikesTimelineUrl(page), {
				waitUntil: "domcontentloaded",
			});
			await page.waitForTimeout(2500);

			let roundsWithoutNewResponses = 0;
			const maxScrollRounds = Number.isFinite(maxTweets)
				? Math.max(8, Math.ceil(maxTweets / 20) * 8)
				: 20_000;

			for (let round = 0; round < maxScrollRounds; round += 1) {
				if (capturedTweetIds.size >= maxTweets) {
					stopReason = "limit";
					break;
				}

				if (mode === "incremental" && knownStreak >= knownLikesStreakToStop) {
					stopReason = "caught-up";
					break;
				}

				const responsesBeforeScroll = capturedResponseCount;
				const tweetsBeforeScroll = capturedTweetIds.size;

				await page
					.locator('article[data-testid="tweet"]')
					.last()
					.scrollIntoViewIfNeeded()
					.catch(() => undefined);
				await page.mouse.wheel(0, 2400);
				await page.keyboard.press("End").catch(() => undefined);
				await page.waitForTimeout(2500);

				if (
					capturedResponseCount > responsesBeforeScroll ||
					capturedTweetIds.size > tweetsBeforeScroll
				) {
					roundsWithoutNewResponses = 0;
					await onProgress({
						phase: "capturing-likes",
						message:
							mode === "incremental"
								? `Captured ${capturedTweetIds.size} likes so far (${newTweetCount} new).`
								: `Captured ${capturedTweetIds.size} likes so far.`,
						scannedCount: capturedTweetIds.size,
						importedCount: 0,
					});
				} else {
					roundsWithoutNewResponses += 1;

					if (roundsWithoutNewResponses >= 6) {
						stopReason = "end-of-timeline";
						break;
					}
				}
			}
		} catch (error) {
			// The window was closed, the network dropped, etc. Keep what was saved.
			interruptedError = error instanceof Error ? error.message : String(error);

			if (!artifactPath) {
				throw error;
			}
		} finally {
			page.off("response", responseHandler);
		}

		return {
			capturedTweetCount: capturedTweetIds.size,
			newTweetCount,
			capturedResponseCount,
			artifactPath,
			stopReason,
			interruptedError,
		};
	}

	private attachPageDiagnostics(page: Page) {
		if (
			(page as Page & { __tlmDiagnosticsAttached?: boolean })
				.__tlmDiagnosticsAttached
		) {
			return;
		}

		(
			page as Page & { __tlmDiagnosticsAttached?: boolean }
		).__tlmDiagnosticsAttached = true;

		page.on("framenavigated", (frame) => {
			if (frame === page.mainFrame()) {
				console.log(`[sync] browser navigated: ${frame.url()}`);
			}
		});

		page.on("pageerror", (error) => {
			console.error(`[sync] browser page error: ${error.message}`);
		});

		page.on("requestfailed", (request) => {
			const failure = request.failure();
			console.error(
				`[sync] request failed: ${request.method()} ${request.url()}${
					failure?.errorText ? ` (${failure.errorText})` : ""
				}`,
			);
		});

		page.on("console", (message) => {
			if (message.type() === "error" || message.type() === "warning") {
				console.log(
					`[sync] browser console ${message.type()}: ${message.text()}`,
				);
			}
		});
	}

	private async hasAuthenticatedSession(page: Page) {
		const cookies = await page.context().cookies("https://x.com");
		return cookies.some((cookie) => cookie.name === "auth_token");
	}

	private async resolveLikesTimelineUrl(page: Page) {
		await page.goto(homeUrl, { waitUntil: "domcontentloaded" });

		const profileLink = page
			.locator('a[data-testid="AppTabBar_Profile_Link"]')
			.first();

		try {
			await profileLink.waitFor({ state: "attached", timeout: 10000 });
			const href = await profileLink.getAttribute("href");

			if (href?.startsWith("/")) {
				return new URL(
					`${href.replace(/\/$/, "")}/likes`,
					"https://x.com",
				).toString();
			}
		} catch {
			// Fall through to a safer generic destination if the profile link cannot be resolved.
		}

		return homeUrl;
	}

	private async waitForAuthenticatedSession(page: Page) {
		const startedAt = Date.now();

		while (Date.now() - startedAt < loginWaitTimeoutMs) {
			if (await this.hasAuthenticatedSession(page)) {
				return;
			}

			await page.waitForTimeout(1500);
		}

		throw new Error("Timed out waiting for an authenticated X session.");
	}
}
