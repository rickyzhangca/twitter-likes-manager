import { createDesktopMediaUrl } from "@/types/desktop";

/** Prefers the downloaded copy so archived files keep working offline. */
export function resolveLocalOrRemote(
	localPath: string | null,
	remoteUrl: string | null,
) {
	if (localPath && window.twitterLikesDesktop) {
		return createDesktopMediaUrl(localPath);
	}

	return remoteUrl;
}
