// Players request a single interval, including open-ended seeks and suffix probes.
export function videoRange(header, size) {
  const match = header?.match(/^bytes=(\d*)-(\d*)$/i);
  if (!match || (!match[1] && !match[2])) return null;
  const start = match[1] ? Number(match[1]) : Math.max(0, size - Number(match[2]));
  const end = match[1] && match[2] ? Math.min(size - 1, Number(match[2])) : size - 1;
  return { start, end };
}

function sliceStream(body, start, end) {
  // Keep memory bounded on concurrent seeks and stop reading after the last byte.
  let offset = 0;
  const slice = new TransformStream({
    transform(chunk, controller) {
      const from = Math.max(0, start - offset);
      const to = Math.min(chunk.byteLength, end + 1 - offset);
      if (from < to) controller.enqueue(chunk.subarray(from, to));
      offset += chunk.byteLength;
      if (offset > end) controller.terminate();
    }
  });
  const { readable, writable } = new FixedLengthStream(end - start + 1);
  // pipeTo propagates failures to the reader and cancels upstream on disconnect.
  body.pipeThrough(slice).pipeTo(writable).catch(() => {});
  return readable;
}

export function videoResponse(request, asset, size) {
  if (asset.status !== 200 || asset.headers.has('Content-Encoding')) return asset;
  const headers = new Headers(asset.headers);
  headers.set('Content-Length', String(size));
  headers.set('Accept-Ranges', 'bytes');
  const validator = request.headers.get('If-Range');
  const matches = !validator || validator === headers.get('Last-Modified') ||
    (validator.startsWith('"') && validator === headers.get('ETag'));
  const range = matches && request.method === 'GET' && videoRange(request.headers.get('Range'), size);
  if (!range) return new Response(asset.body, { headers });

  const { start, end } = range;
  if (start > end) {
    asset.body.cancel();
    return new Response(null, { status: 416, headers: { 'Content-Range': `bytes */${size}` } });
  }
  headers.set('Content-Range', `bytes ${start}-${end}/${size}`);
  headers.set('Content-Length', String(end - start + 1));
  const body = start === 0 && end === size - 1 ? asset.body : sliceStream(asset.body, start, end);
  return new Response(body, { status: 206, headers });
}
