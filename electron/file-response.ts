import { createReadStream } from "node:fs";
import { stat } from "node:fs/promises";
import path from "node:path";
import { Readable } from "node:stream";

/**
 * Streams a local file and honours HTTP Range requests, so large videos can
 * seek without being read into memory first.
 */
export async function createFileResponse(filePath: string, rangeHeader: string | null) {
	const { size } = await stat(filePath);
	const headers = new Headers({
		"content-type": resolveMediaContentType(filePath),
		"accept-ranges": "bytes",
		"cache-control": "public, max-age=31536000, immutable",
	});
	const range = parseByteRange(rangeHeader, size);

	if (range === "unsatisfiable") {
		headers.set("content-range", `bytes */${size}`);
		return new Response(null, { status: 416, headers });
	}

	const { start, end } = range ?? { start: 0, end: size - 1 };
	const body =
		size === 0
			? null
			: (Readable.toWeb(createReadStream(filePath, { start, end })) as ReadableStream);

	headers.set("content-length", String(size === 0 ? 0 : end - start + 1));

	if (range) {
		headers.set("content-range", `bytes ${start}-${end}/${size}`);
	}

	return new Response(body, { status: range ? 206 : 200, headers });
}

export function parseByteRange(
	header: string | null,
	size: number,
): { start: number; end: number } | "unsatisfiable" | null {
	const match = header ? /^bytes=(\d*)-(\d*)$/.exec(header.trim()) : null;

	if (!match || (!match[1] && !match[2])) {
		return null;
	}

	let start: number;
	let end: number;

	if (!match[1]) {
		// Suffix range: the last N bytes.
		start = Math.max(0, size - Number(match[2]));
		end = size - 1;
	} else {
		start = Number(match[1]);
		end = match[2] ? Math.min(Number(match[2]), size - 1) : size - 1;
	}

	if (start >= size || start > end) {
		return "unsatisfiable";
	}

	return { start, end };
}

function resolveMediaContentType(filePath: string) {
	switch (path.extname(filePath).toLowerCase()) {
		case ".jpg":
		case ".jpeg":
			return "image/jpeg";
		case ".png":
			return "image/png";
		case ".gif":
			return "image/gif";
		case ".webp":
			return "image/webp";
		case ".mp4":
			return "video/mp4";
		default:
			return "application/octet-stream";
	}
}
