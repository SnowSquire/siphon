/**
 * Minimal Twitch IRC-over-WebSocket mock, beside the Hermes one (8001).
 *
 * The daemon's chat client (`crates/daemon/src/chat.rs`) connects here when
 * `SIPHON_CHAT_URL` points at it: it sends `PASS`/`NICK`/`CAP REQ`, joins
 * rooms, and sends `PRIVMSG`s. This server answers the greeting, echoes
 * joins with the `ROOMSTATE`/`USERSTATE` pair Twitch sends, replays a small
 * scripted exchange per room (an emote-ranged message, a reply, an action,
 * a sub notice, then a deletion), and answers a client's own `PRIVMSG` with
 * a canned reply from a mock fan.
 */
import { createHash } from "node:crypto";
import { createServer, type IncomingMessage } from "node:http";
import type { Duplex } from "node:stream";

const GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const OP_TEXT = 0x1;
const OP_CLOSE = 0x8;
const OP_PING = 0x9;

interface Client {
  socket: Duplex;
  buffer: Buffer;
  nick: string;
  fragments: Buffer[];
  fragmentOpcode: number | undefined;
  closed: boolean;
}

function encodeFrame(opcode: number, payload: Buffer): Buffer {
  const len = payload.length;
  let header: Buffer;
  if (len < 126) {
    header = Buffer.from([0x80 | opcode, len]);
  } else if (len <= 0xffff) {
    header = Buffer.alloc(4);
    header[0] = 0x80 | opcode;
    header[1] = 126;
    header.writeUInt16BE(len, 2);
  } else {
    header = Buffer.alloc(10);
    header[0] = 0x80 | opcode;
    header[1] = 127;
    header.writeBigUInt64BE(BigInt(len), 2);
  }
  return Buffer.concat([header, payload]);
}

function sendLine(client: Client, line: string): void {
  if (!client.closed) {
    client.socket.write(encodeFrame(OP_TEXT, Buffer.from(`${line}\r\n`)));
  }
}

let seq = 0;
function msgId(): string {
  seq += 1;
  return `mock-msg-${seq}`;
}

function privmsg(channel: string, user: string, display: string, text: string, extraTags = ""): string {
  const now = Date.now();
  return (
    `@badges=subscriber/6;color=#FF7F50;display-name=${display};emotes=;first-msg=0;id=${msgId()};mod=0;subscriber=1;tmi-sent-ts=${now};turbo=0;user-id=424242;user-type= ${extraTags}` +
    `:${user}!${user}@${user}.tmi.twitch.tv PRIVMSG #${channel} :${text}`
  );
}

/** The scripted exchange replayed on every join. */
function replay(client: Client, channel: string): void {
  const now = Date.now();
  const firstId = msgId();
  sendLine(
    client,
    `@badges=subscriber/6;color=#FF7F50;display-name=MockFan;emotes=25:6-10;id=${firstId};mod=0;subscriber=1;tmi-sent-ts=${now};user-id=424242;user-type= :mockfan!mockfan@mockfan.tmi.twitch.tv PRIVMSG #${channel} :hello Kappa world`,
  );
  sendLine(
    client,
    `@badges=;color=#1E90FF;display-name=MockFan;id=${msgId()};reply-parent-display-name=MockFan;reply-parent-msg-body=hello Kappa world;reply-parent-msg-id=${firstId};reply-parent-user-id=424242;reply-parent-user-login=mockfan;reply-thread-parent-msg-id=${firstId};reply-thread-parent-user-login=mockfan;tmi-sent-ts=${now};user-id=424242;user-type= :mockfan!mockfan@mockfan.tmi.twitch.tv PRIVMSG #${channel} :@MockFan nice one`,
  );
  sendLine(
    client,
    privmsg(channel, "mockfan", "MockFan", "\u0001ACTION waves at chat\u0001"),
  );
  sendLine(
    client,
    `@badges=subscriber/12;id=${msgId()};msg-id=sub;msg-param-cumulative-months=3;msg-param-sub-plan=Prime;system-msg=MockSub\\ssubscribed\\sat\\sTier\\s1.;tmi-sent-ts=${now};user-id=777;user-type= :mocksub!mocksub@mocksub.tmi.twitch.tv USERNOTICE #${channel} :thanks for the show`,
  );
  const doomed = msgId();
  sendLine(
    client,
    `@badges=;id=${doomed};tmi-sent-ts=${now};user-id=999;user-type= :spammer!spammer@spammer.tmi.twitch.tv PRIVMSG #${channel} :buy things`,
  );
  sendLine(
    client,
    `@login=spammer;room-id=1;target-msg-id=${doomed};tmi-sent-ts=${now} :tmi.twitch.tv CLEARMSG #${channel} :buy things`,
  );
}

function handleLine(client: Client, line: string): void {
  console.log(`chat: ${line}`);
  if (line.startsWith("PASS ")) {
    return;
  }
  if (line.startsWith("NICK ")) {
    client.nick = line.slice(5).trim();
    sendLine(client, `:tmi.twitch.tv CAP * ACK :twitch.tv/commands twitch.tv/tags`);
    sendLine(client, `:tmi.twitch.tv 001 ${client.nick} :Welcome, GLHF!`);
    sendLine(
      client,
      `@display-name=${client.nick};id=${msgId()} :tmi.twitch.tv GLOBALUSERSTATE`,
    );
    return;
  }
  if (line.startsWith("CAP ")) {
    return;
  }
  if (line.startsWith("PING")) {
    sendLine(client, ":tmi.twitch.tv PONG :tmi.twitch.tv");
    return;
  }
  const join = line.match(/^JOIN #(.+)$/);
  if (join) {
    const channel = join[1]!;
    sendLine(client, `:${client.nick}!${client.nick}@${client.nick}.tmi.twitch.tv JOIN #${channel}`);
    sendLine(
      client,
      `@emote-only=0;followers-only=0;r9k=0;slow=0;subs-only=0 :tmi.twitch.tv ROOMSTATE #${channel}`,
    );
    sendLine(
      client,
      `@color=#FFFFFF;display-name=${client.nick};emote-sets=0;id=${msgId()};mod=1;subscriber=0;turbo=0;user-id=1;user-type= :tmi.twitch.tv USERSTATE #${channel}`,
    );
    sendLine(client, `:tmi.twitch.tv 366 ${client.nick} #${channel} :End of /NAMES list`);
    replay(client, channel);
    return;
  }
  if (line.startsWith("PART ")) {
    const channel = line.slice(5).trim().replace(/^#/, "");
    sendLine(client, `:${client.nick}!${client.nick}@${client.nick}.tmi.twitch.tv PART #${channel}`);
    return;
  }
  const priv = line.match(/PRIVMSG #([^ ]+) :(.*)$/);
  if (priv) {
    const [, channel, text] = priv;
    console.log(`chat: client said in #${channel}: ${text}`);
    sendLine(client, privmsg(channel!, "mockfan", "MockFan", "mock hears you"));
  }
}

function handleFrame(client: Client, fin: boolean, opcode: number, payload: Buffer): void {
  if (opcode === 0 || opcode === OP_TEXT || opcode === 0x2) {
    if (opcode !== 0) {
      client.fragmentOpcode = opcode;
    }
    client.fragments.push(payload);
    if (!fin) {
      return;
    }
    const kind = client.fragmentOpcode;
    const text = Buffer.concat(client.fragments).toString("utf8");
    client.fragments = [];
    client.fragmentOpcode = undefined;
    if (kind === OP_TEXT) {
      for (const line of text.split(/\r?\n/)) {
        if (line.trim()) {
          handleLine(client, line.trim());
        }
      }
    }
    return;
  }
  if (opcode === OP_PING) {
    client.socket.write(encodeFrame(0xa, payload));
  } else if (opcode === OP_CLOSE) {
    client.socket.write(encodeFrame(OP_CLOSE, payload.subarray(0, 2)));
    client.closed = true;
    client.socket.end();
  }
}

function drain(client: Client): void {
  for (;;) {
    const buffer = client.buffer;
    if (buffer.length < 2) {
      return;
    }
    const first = buffer[0]!;
    const second = buffer[1]!;
    if ((second & 0x80) === 0) {
      client.socket.destroy();
      return;
    }
    let len = second & 0x7f;
    let offset = 2;
    if (len === 126) {
      if (buffer.length < 4) return;
      len = buffer.readUInt16BE(2);
      offset = 4;
    } else if (len === 127) {
      if (buffer.length < 10) return;
      const bytes = Buffer.alloc(8);
      bytes.copy(buffer.subarray(2, 10));
      len = Number(bytes.readBigUInt64BE(0));
      offset = 10;
    }
    const payloadOffset = offset + 4;
    if (buffer.length < payloadOffset + len) {
      return;
    }
    const mask = buffer.subarray(offset, payloadOffset);
    const payload = Buffer.from(buffer.subarray(payloadOffset, payloadOffset + len));
    for (let i = 0; i < payload.length; i++) {
      payload[i]! ^= mask[i % 4]!;
    }
    client.buffer = buffer.subarray(payloadOffset + len);
    handleFrame(client, (first & 0x80) !== 0, first & 0x0f, payload);
    if (client.closed) {
      return;
    }
  }
}

/** Starts the IRC-over-WebSocket mock on 127.0.0.1:8002. */
export function startChat(): void {
  const server = createServer();
  server.on("upgrade", (req: IncomingMessage, socket: Duplex, head: Buffer) => {
    if (typeof req.headers["sec-websocket-key"] !== "string") {
      socket.destroy();
      return;
    }
    const accept = createHash("sha1")
      .update(req.headers["sec-websocket-key"] + GUID)
      .digest("base64");
    socket.write(
      "HTTP/1.1 101 Switching Protocols\r\n" +
        "Upgrade: websocket\r\n" +
        "Connection: Upgrade\r\n" +
        `Sec-WebSocket-Accept: ${accept}\r\n\r\n`,
    );
    const client: Client = {
      socket,
      buffer: head,
      nick: "mockuser",
      fragments: [],
      fragmentOpcode: undefined,
      closed: false,
    };
    socket.on("data", (chunk: Buffer) => {
      client.buffer = Buffer.concat([client.buffer, chunk]);
      drain(client);
    });
    socket.on("close", () => {
      client.closed = true;
    });
    socket.on("error", () => {
      socket.destroy();
    });
  });
  server.listen(8002, "127.0.0.1", () => {
    console.log("chat: ws://127.0.0.1:8002/");
  });
}
