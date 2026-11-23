import { Fragment } from "react";

import { resolveLocalOrRemote } from "@/lib/media-source";
import { cn } from "@/lib/utils";
import type { ArchiveTweetCard, ArchiveTweetPreview } from "@/types/desktop";

export function TweetAvatar({
	author,
	className,
}: {
	author: ArchiveTweetPreview["author"];
	className?: string;
}) {
	const source = resolveLocalOrRemote(author.avatarLocalPath, author.avatarUrl);

	return source ? (
		<img
			src={source}
			alt=""
			className={cn("shrink-0 rounded-full object-cover", className)}
			loading="lazy"
		/>
	) : (
		<div className={cn("shrink-0 rounded-full bg-foreground opacity-30", className)} />
	);
}

const urlPattern = /(https?:\/\/[^\s<>"]+[^\s<>".,;:!?)\]}'"])/g;

/** Tweet text with preserved line breaks and clickable links. */
export function TweetText({ text, className }: { text: string; className?: string }) {
	if (!text) {
		return null;
	}

	const parts = text.split(urlPattern);

	return (
		<p className={cn("text-sm whitespace-pre-wrap break-words", className)}>
			{parts.map((part, index) =>
				index % 2 === 1 ? (
					<a
						key={index}
						href={part}
						target="_blank"
						rel="noopener noreferrer"
						className="text-blue-600 hover:underline"
					>
						{formatDisplayUrl(part)}
					</a>
				) : (
					<Fragment key={index}>{part}</Fragment>
				),
			)}
		</p>
	);
}

function formatDisplayUrl(url: string) {
	const display = url.replace(/^https?:\/\/(www\.)?/, "");
	return display.length > 48 ? `${display.slice(0, 47)}…` : display;
}

export function TweetReplyContext({
	replyTo,
}: {
	replyTo: ArchiveTweetPreview["replyTo"];
}) {
	if (!replyTo) {
		return null;
	}

	const href = replyTo.username
		? `https://x.com/${replyTo.username}/status/${replyTo.statusId}`
		: `https://x.com/i/web/status/${replyTo.statusId}`;

	return (
		<p className="text-xs text-muted-foreground">
			Replying to{" "}
			<a
				href={href}
				target="_blank"
				rel="noopener noreferrer"
				className="text-blue-600 hover:underline"
			>
				{replyTo.username ? `@${replyTo.username}` : "a tweet"}
			</a>
		</p>
	);
}

export function TweetCard({ card }: { card: ArchiveTweetCard | null }) {
	if (!card) {
		return null;
	}

	if (card.kind === "poll") {
		const total = card.choices.reduce((sum, choice) => sum + choice.count, 0);

		return (
			<div className="grid max-w-135 gap-1.5 rounded-xl border border-border p-3 text-sm">
				{card.choices.map((choice) => {
					const share = total > 0 ? Math.round((choice.count / total) * 100) : 0;

					return (
						<div key={choice.label} className="relative overflow-hidden rounded-md">
							<div
								className="absolute inset-y-0 left-0 bg-muted"
								style={{ width: `${share}%` }}
							/>
							<div className="relative flex justify-between gap-3 px-2 py-1">
								<span>{choice.label}</span>
								<span className="tabular-nums text-muted-foreground">{share}%</span>
							</div>
						</div>
					);
				})}
				<p className="text-xs text-muted-foreground">
					{total.toLocaleString()} vote{total === 1 ? "" : "s"}
					{card.isFinal ? " · Final results" : ""}
				</p>
			</div>
		);
	}

	const imageSource = resolveLocalOrRemote(card.imageLocalPath, card.imageUrl);
	const content = (
		<>
			{imageSource ? (
				<img
					src={imageSource}
					alt=""
					loading="lazy"
					className="aspect-[1.91/1] w-full object-cover"
					onError={(event) => {
						// Card image URLs expire on X's CDN; hide them rather than show a broken box.
						event.currentTarget.style.display = "none";
					}}
				/>
			) : null}
			<div className="grid gap-0.5 p-3 text-sm">
				{card.domain ? (
					<span className="text-xs text-muted-foreground">{card.domain}</span>
				) : null}
				{card.title ? <span className="font-medium">{card.title}</span> : null}
				{card.description ? (
					<span className="line-clamp-2 text-muted-foreground">{card.description}</span>
				) : null}
			</div>
		</>
	);
	const className =
		"block max-w-135 overflow-hidden rounded-xl border border-border hover:bg-muted/40";

	return card.url ? (
		<a href={card.url} target="_blank" rel="noopener noreferrer" className={className}>
			{content}
		</a>
	) : (
		<div className={className}>{content}</div>
	);
}
