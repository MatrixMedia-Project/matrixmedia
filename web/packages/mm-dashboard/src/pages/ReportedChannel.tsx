import type { ReportedChannel as Channel } from '../types';

const STATES: Record<Channel['state'], string | null> = {
  open: null,
  blocked: 'It is blocked: no broadcasts, no recordings, no new subscriptions, in no search and no Feed.',
  closing:
    'It is being closed, and not everybody is out yet. That cannot be undone. The server finishes it by itself. ' +
    'If people are still in it after an hour, choose Close channel again.',
  closed: 'It is closed for good. Nobody of this server can enter it.',
  unknown: null,
};

const count = (n: number, one: string, many: string) => `${n} ${n === 1 ? one : many}`;

/** What a moderator should know of a channel before they decide. */
export function ReportedChannel({ channel }: { channel: Channel | Error | null }) {
  if (channel === null) return <p>Loading the channel...</p>;
  if (channel instanceof Error) {
    return <p role="alert">The channel could not be looked up: {channel.message}</p>;
  }
  const elsewhere = (channel.people ?? 0) - (channel.people_here ?? 0);
  const facts = [
    channel.people_here !== null && `${count(channel.people_here, 'person', 'people')} of this server`,
    elsewhere > 0 && `${elsewhere} of other servers`,
    // Of a closed one the Matrix server has forgotten it.
    channel.state !== 'closed' && channel.public !== null && (channel.public ? 'public' : 'by invitation'),
    channel.encrypted && 'encrypted',
    channel.broadcasts > 0 && 'a broadcast is running',
    count(channel.recordings, 'recording', 'recordings'),
    channel.subscribers > 0 && count(channel.subscribers, 'subscriber', 'subscribers'),
  ];
  return (
    <section className="mm-reported">
      <h3>Reported channel</h3>
      <blockquote>
        {channel.name ?? '(no name)'}
        {channel.topic && `\n${channel.topic}`}
      </blockquote>
      <p>{facts.filter(Boolean).join(' · ')}</p>
      {channel.creator && <p className="mm-reported-note">Made by {channel.creator}</p>}
      {STATES[channel.state] && <p>{STATES[channel.state]}</p>}
      {channel.state !== 'open' && channel.broadcasts + channel.renewing > 0 && (
        <p role="alert">
          {[
            channel.broadcasts > 0 && count(channel.broadcasts, 'broadcast', 'broadcasts'),
            channel.renewing > 0 && count(channel.renewing, 'subscription', 'subscriptions'),
          ]
            .filter(Boolean)
            .join(' and ')}{' '}
          could not be ended yet. The server tries again every few minutes.
        </p>
      )}
      {channel.silent && (
        <p role="alert">
          The Matrix server does not say what channel this is. It can be blocked all the same; closing it and locking
          its files has to wait. ({channel.silent})
        </p>
      )}
      {channel.why_not && <p>{channel.why_not}</p>}
    </section>
  );
}
