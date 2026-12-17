import videoSizes from './build/media/video-sizes.json' with { type: 'json' };
import { handleReleaseRequest } from './server/releases.mjs';
import { videoResponse } from './server/video.mjs';

export default {
  async fetch(request, env) {
    const path = new URL(request.url).pathname.replace(/\/$/, '');
    if (path === '/download' || path === '/api/releases') return handleReleaseRequest(request);
    const asset = await env.ASSETS.fetch(request);
    return Object.hasOwn(videoSizes, path) ? videoResponse(request, asset, videoSizes[path]) : asset;
  }
};
