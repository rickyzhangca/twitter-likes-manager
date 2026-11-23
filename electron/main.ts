import { readFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
	app,
	BrowserWindow,
	clipboard,
	dialog,
	ipcMain,
	nativeImage,
	protocol,
	shell,
} from "electron";
import {
	type ArchiveQueryOptions,
	type DesktopAppState,
	desktopChannels,
	desktopMediaScheme,
	type SyncStartOptions,
} from "../src/types/desktop";
import { ArchiveStore } from "./archive-store";
import { createFileResponse } from "./file-response";
import { SyncService } from "./sync-service";

const applicationName = "Twitter Likes Manager";
const __dirname = path.dirname(fileURLToPath(import.meta.url));
const preloadPath = path.join(__dirname, "preload.mjs");
let archiveStore: ArchiveStore | null = null;
let syncService: SyncService | null = null;

protocol.registerSchemesAsPrivileged([
	{
		scheme: desktopMediaScheme,
		privileges: {
			standard: true,
			secure: true,
			supportFetchAPI: true,
			stream: true,
			corsEnabled: true,
		},
	},
]);

app.setName(applicationName);
app.setPath("userData", path.join(app.getPath("appData"), applicationName));

function getAppState(): DesktopAppState {
	const archiveState = archiveStore?.getAppState() ?? {
		dataDirectory: app.getPath("userData"),
		services: [
			{
				id: "electron-shell",
				label: "Electron shell",
				status: "ready",
			},
			{
				id: "storage-layer",
				label: "Local storage",
				status: "blocked",
			},
			{
				id: "capture-worker",
				label: "Capture worker",
				status: "planned",
			},
		],
	};

	return {
		runtime: "electron",
		appName: app.getName(),
		appVersion: app.getVersion(),
		isPackaged: app.isPackaged,
		platform: process.platform,
		dataDirectory: archiveState.dataDirectory,
		versions: {
			node: process.versions.node,
			chrome: process.versions.chrome,
			electron: process.versions.electron,
		},
		services: archiveState.services,
	};
}

function registerIpcHandlers() {
	ipcMain.handle(desktopChannels.getAppState, () => getAppState());
	ipcMain.handle(
		desktopChannels.getArchiveSnapshot,
		(_event, options?: ArchiveQueryOptions) => {
			if (!archiveStore) {
				throw new Error("Archive store is not initialized");
			}

			return archiveStore.getArchiveSnapshot(options);
		},
	);
	ipcMain.handle(
		desktopChannels.deleteTweets,
		(_event, tweetIds: string[]) => {
			if (!archiveStore) {
				throw new Error("Archive store is not initialized");
			}

			archiveStore.deleteTweets(tweetIds);
		},
	);
	ipcMain.handle(
		desktopChannels.saveTweetTags,
		(_event, tweetId: string, tagNames: string[]) => {
			if (!archiveStore) {
				throw new Error("Archive store is not initialized");
			}

			archiveStore.saveTweetTags(tweetId, tagNames);
		},
	);
	ipcMain.handle(
		desktopChannels.deleteTag,
		(_event, tagName: string) => {
			if (!archiveStore) {
				throw new Error("Archive store is not initialized");
			}

			archiveStore.deleteTag(tagName);
		},
	);
	ipcMain.handle(desktopChannels.getSyncState, () => {
		if (!syncService) {
			throw new Error("Sync service is not initialized");
		}

		return syncService.getSyncState();
	});
	ipcMain.handle(
		desktopChannels.startSync,
		(_event, options?: SyncStartOptions) => {
			if (!syncService) {
				throw new Error("Sync service is not initialized");
			}

			return syncService.startSync(options);
		},
	);
	ipcMain.handle(desktopChannels.resumeSync, () => {
		if (!syncService) {
			throw new Error("Sync service is not initialized");
		}

		return syncService.resumeSync();
	});
	ipcMain.handle(desktopChannels.retryFailedMediaForRun, (_event, runId: string) => {
		if (!syncService) {
			throw new Error("Sync service is not initialized");
		}

		return syncService.retryFailedMediaForRun(runId);
	});
	ipcMain.handle(desktopChannels.ping, () => "pong");
	ipcMain.handle(desktopChannels.openDataDirectory, async () => {
		const result = await shell.openPath(app.getPath("userData"));

		if (result) {
			throw new Error(result);
		}
	});
	ipcMain.handle(desktopChannels.copyImageToClipboard, async (_event, localPath: string) => {
		const image = nativeImage.createFromBuffer(await readFile(localPath));
		clipboard.writeImage(image);
	});
	ipcMain.handle(desktopChannels.showItemInFolder, (_event, localPath: string) => {
		shell.showItemInFolder(localPath);
	});
	ipcMain.handle(desktopChannels.startMediaDownload, () => {
		if (!syncService) {
			throw new Error("Sync service is not initialized");
		}

		return syncService.startMediaDownload();
	});
	ipcMain.handle(desktopChannels.rebuildArchive, () => {
		if (!syncService) {
			throw new Error("Sync service is not initialized");
		}

		return syncService.rebuildArchive();
	});
	ipcMain.handle(desktopChannels.exportArchive, async (event) => {
		if (!archiveStore) {
			throw new Error("Archive store is not initialized");
		}

		const window = BrowserWindow.fromWebContents(event.sender);
		const dialogOptions: Electron.OpenDialogOptions = {
			title: "Choose where to save the export",
			buttonLabel: "Export here",
			properties: ["openDirectory", "createDirectory"],
		};
		const selection = window
			? await dialog.showOpenDialog(window, dialogOptions)
			: await dialog.showOpenDialog(dialogOptions);

		if (selection.canceled || selection.filePaths.length === 0) {
			return null;
		}

		const result = archiveStore.exportTo(selection.filePaths[0]);
		shell.showItemInFolder(result.directory);
		return result;
	});
	ipcMain.handle(desktopChannels.importXArchiveLikes, async (event) => {
		if (!archiveStore) {
			throw new Error("Archive store is not initialized");
		}

		const window = BrowserWindow.fromWebContents(event.sender);
		const dialogOptions: Electron.OpenDialogOptions = {
			title: "Select like.js from your X data archive",
			buttonLabel: "Import",
			properties: ["openFile"],
			filters: [{ name: "X archive likes", extensions: ["js"] }],
		};
		const selection = window
			? await dialog.showOpenDialog(window, dialogOptions)
			: await dialog.showOpenDialog(dialogOptions);

		if (selection.canceled || selection.filePaths.length === 0) {
			return null;
		}

		return archiveStore.importXArchiveLikes(
			await readFile(selection.filePaths[0], "utf8"),
		);
	});
}

function registerMediaProtocol() {
	protocol.handle(desktopMediaScheme, async (request) => {
		if (!archiveStore) {
			return new Response("Archive store is not initialized", {
				status: 503,
			});
		}

		const requestUrl = new URL(request.url);
		const requestedPath = requestUrl.searchParams.get("path");

		if (!requestedPath) {
			return new Response("Missing media path", { status: 400 });
		}

		if (
			requestUrl.protocol !== `${desktopMediaScheme}:` ||
			requestUrl.hostname !== "local-file" ||
			(requestUrl.pathname !== "" && requestUrl.pathname !== "/")
		) {
			return new Response("Forbidden media path", { status: 403 });
		}

		const mediaRoot = path.resolve(archiveStore.mediaDirectory);
		const resolvedPath = path.resolve(requestedPath);
		const relativePath = path.relative(mediaRoot, resolvedPath);

		if (relativePath.startsWith("..") || path.isAbsolute(relativePath)) {
			return new Response("Forbidden media path", { status: 403 });
		}

		try {
			return await createFileResponse(resolvedPath, request.headers.get("range"));
		} catch (error) {
			console.warn(
				`[desktop-media] failed to read ${resolvedPath}: ${error instanceof Error ? error.message : String(error)}`,
			);
			return new Response("Media not found", { status: 404 });
		}
	});
}

async function createMainWindow() {
	const window = new BrowserWindow({
		width: 1480,
		height: 960,
		minWidth: 1180,
		minHeight: 760,
		backgroundColor: "#0f0f10",
		titleBarStyle: process.platform === "darwin" ? "hiddenInset" : "default",
		webPreferences: {
			preload: preloadPath,
			contextIsolation: true,
			nodeIntegration: false,
		},
	});

	// Links in tweets open in the default browser, never in an app window.
	window.webContents.setWindowOpenHandler(({ url }) => {
		if (/^https?:\/\//i.test(url)) {
			void shell.openExternal(url);
		}

		return { action: "deny" };
	});

	if (process.env.VITE_DEV_SERVER_URL) {
		await window.loadURL(process.env.VITE_DEV_SERVER_URL);
		window.webContents.openDevTools({ mode: "detach" });
	} else {
		await window.loadFile(path.join(__dirname, "../dist/index.html"));
	}
}

process.on("message", (message) => {
	if (message !== "electron-vite&type=hot-reload") {
		return;
	}

	for (const window of BrowserWindow.getAllWindows()) {
		window.webContents.reload();
	}
});

app.whenReady().then(async () => {
	archiveStore = new ArchiveStore({ dataDirectory: app.getPath("userData") });
	syncService = new SyncService(archiveStore);

	if (archiveStore.needsCaptureRebuild) {
		// One-time upgrade: recover like order, raw JSON, expanded links, cards
		// and likes older imports dropped, from the saved captures.
		try {
			syncService.rebuildArchive();
		} catch (error) {
			console.error(
				`[archive] one-time rebuild failed: ${error instanceof Error ? error.message : String(error)}`,
			);
		}
	}

	registerMediaProtocol();
	registerIpcHandlers();
	await createMainWindow();

	if (process.env.TLM_AUTOSTART_SYNC === "1") {
		syncService.startSync();
	}

	app.on("activate", async () => {
		if (BrowserWindow.getAllWindows().length === 0) {
			await createMainWindow();
		}
	});
});

app.on("window-all-closed", () => {
	if (process.platform !== "darwin") {
		app.quit();
	}
});
