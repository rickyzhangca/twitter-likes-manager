/* eslint-disable react-refresh/only-export-components */

import { createFileRoute } from "@tanstack/react-router";
import type { ReactNode } from "react";

import { Button } from "@/components/ui/button";
import { useWorkspace } from "@/hooks/use-workspace";

export const Route = createFileRoute("/settings")({
	component: SettingsPage,
});

function SettingsPage() {
	const {
		activeMaintenanceTask,
		handleExportArchive,
		handleImportXArchiveLikes,
		handleOpenDataDirectory,
		handleRebuildArchive,
		isOpeningDataDir,
		syncState,
	} = useWorkspace();
	const isDesktop = Boolean(window.twitterLikesDesktop);
	const isBusy =
		activeMaintenanceTask !== null || Boolean(syncState.activeRun) || !isDesktop;

	return (
		<div className="grid max-w-2xl gap-8">
			<SettingsSection
				title="Data directory"
				description="The database, downloaded media, saved captures and the browser profile used for sync all live here."
			>
				<Button
					onClick={() => {
						void handleOpenDataDirectory();
					}}
					disabled={isOpeningDataDir || !isDesktop}
				>
					{isOpeningDataDir ? "Opening data directory..." : "Open data directory"}
				</Button>
			</SettingsSection>

			<SettingsSection
				title="Export"
				description="Writes a consistent copy of the database and a portable likes.json (every like, newest first, with tags and media paths) into a new folder. Media files stay in the data directory."
			>
				<Button
					variant="outline"
					onClick={() => {
						void handleExportArchive();
					}}
					disabled={isBusy}
				>
					{activeMaintenanceTask === "export" ? "Exporting..." : "Export archive..."}
				</Button>
			</SettingsSection>

			<SettingsSection
				title="Import from X data archive"
				description="Pick data/like.js from X's “Download an archive of your data”. Adds likes the timeline sync could not reach, with their text only; a later sync fills in the author and media if X still shows them."
			>
				<Button
					variant="outline"
					onClick={() => {
						void handleImportXArchiveLikes();
					}}
					disabled={isBusy}
				>
					{activeMaintenanceTask === "import" ? "Importing..." : "Import like.js..."}
				</Button>
			</SettingsSection>

			<SettingsSection
				title="Rebuild archive"
				description="Re-imports every saved capture and re-parses the stored raw tweet JSON. Downloaded media, tags and removed tweets are kept as they are."
			>
				<Button
					variant="outline"
					onClick={() => {
						void handleRebuildArchive();
					}}
					disabled={isBusy}
				>
					{activeMaintenanceTask === "rebuild" ? "Rebuilding..." : "Rebuild archive"}
				</Button>
			</SettingsSection>
		</div>
	);
}

function SettingsSection({
	title,
	description,
	children,
}: {
	title: string;
	description: string;
	children: ReactNode;
}) {
	return (
		<section className="grid gap-3">
			<div className="grid gap-1">
				<h2 className="text-sm font-medium">{title}</h2>
				<p className="text-sm leading-6 text-muted-foreground">{description}</p>
			</div>
			<div>{children}</div>
		</section>
	);
}
