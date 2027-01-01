import type { ReportedContent, ReportedFile } from '../types';

const FILE_STATES: Record<ReportedFile['state'], string> = {
  open: 'can be loaded',
  locked: 'locked',
  protected: 'cannot be locked, an admin of the Matrix server has protected it',
  not_here: 'not on this server',
  unknown: 'the Matrix server did not say whether it is locked',
};

function size(bytes: number): string {
  if (bytes < 1000) return `${bytes} B`;
  return bytes < 1_000_000
    ? `${Math.round(bytes / 1000)} KB`
    : `${(bytes / 1_000_000).toFixed(1)} MB`;
}

/** One version of the message. Apps differ in which of its texts they show. */
function Words({ texts }: { texts: string[] }) {
  if (texts.length === 0) return <p>(no text)</p>;
  return texts.map((text, i) => (
    <div key={i}>
      {i > 0 && <p className="mm-reported-note">Some apps show this instead:</p>}
      <blockquote>{text}</blockquote>
    </div>
  ));
}

function FileLine({ file, author }: { file: ReportedFile; author?: string | null }) {
  const facts = [
    file.media_type,
    typeof file.size === 'number' ? size(file.size) : null,
    file.uploaded_by &&
      `uploaded by ${file.uploaded_by}${file.uploaded_by === author ? '' : ' (not the author)'}`,
    FILE_STATES[file.state],
  ];
  return (
    <li title={file.uri}>
      {[file.name || 'File', ...facts].filter(Boolean).join(' · ')}
    </li>
  );
}

/** What was written and which files came with it. Never a picture: nobody has to see it here. */
export function ReportedMessage({
  content,
  author,
}: {
  content: ReportedContent | Error | null;
  author?: string | null;
}) {
  if (content === null) return <p>Loading the message...</p>;
  if (content instanceof Error) {
    return <p role="alert">The message could not be looked up: {content.message}</p>;
  }
  const { state, versions, files, why_not: whyNot } = content;
  return (
    <section className="mm-reported">
      <h3>Reported message</h3>
      {state === 'encrypted' && (
        <p>
          It is encrypted: the server cannot read it and does not see which files belong to it. If the
          account is from this server, “Lock all their files” reaches them.
        </p>
      )}
      {versions.map((texts, i) => (
        <div key={i}>
          {i > 0 && <p className="mm-reported-note">Changed later to:</p>}
          {i === 1 && content.more_versions > 0 && <p>({content.more_versions} more changes before this one)</p>}
          <Words texts={texts} />
        </div>
      ))}
      {versions.length === 0 && state === 'shown' && <p>It has no text ({content.kind}).</p>}
      {content.maybe_more && (
        <p>It may have been changed more often: not everything the author wrote later could be looked through.</p>
      )}
      {files.length > 0 && (
        <>
          <p className="mm-reported-note">Files (they are never shown here):</p>
          <ul>
            {files.map((file) => (
              <FileLine key={file.uri} file={file} author={author} />
            ))}
            {content.more_files > 0 && <li>and {content.more_files} more</li>}
          </ul>
        </>
      )}
      {content.odd_files > 0 && (
        <p>
          {content.odd_files} of its files {content.odd_files === 1 ? 'has' : 'have'} an address that the server
          cannot read. They cannot be locked from here.
        </p>
      )}
      {state === 'deleted' && !whyNot && (
        <p>The message is deleted, but changed versions of it are still on the server.</p>
      )}
      {whyNot && (
        <p>
          {(state === 'shown' || state === 'encrypted') && 'It cannot be deleted from here. '}
          {whyNot}
        </p>
      )}
    </section>
  );
}
