import fs from 'node:fs/promises';
import http from 'node:http';
import { gzipSync } from 'node:zlib';

const readyFile = process.argv[2];
if (!readyFile) throw new Error('Expected a ready-file path');

const validGzipBackup = gzipSync(
  Buffer.from(
    JSON.stringify({
      schema: 1,
      version: '0.8.9-beta.6',
      createdAt: '2026-09-01T00:00:00.000Z',
      files: [],
    }),
    'utf8',
  ),
);

const server = http.createServer((request, response) => {
  if (request.url !== '/api/admin/backup') {
    response.writeHead(404).end();
    return;
  }
  if (request.headers.authorization === 'Bearer eaw_backup_plain_error') {
    response.writeHead(503, { 'content-type': 'text/plain' });
    response.end('Backup upstream unavailable');
    return;
  }
  if (request.headers.authorization === 'Bearer eaw_backup_html_200') {
    response.writeHead(200, { 'content-type': 'text/html; charset=utf-8' });
    response.end('<html><body>Proxy login page</body></html>');
    return;
  }
  if (request.headers.authorization === 'Bearer eaw_backup_bad_manifest') {
    response.writeHead(200, { 'content-type': 'application/gzip' });
    response.end(gzipSync('{"schema":1,"files":['));
    return;
  }
  if (request.headers.authorization === 'Bearer eaw_backup_no_type') {
    response.writeHead(200);
    response.end(validGzipBackup);
    return;
  }
  if (request.headers.authorization !== 'Bearer eaw_backup_test') {
    response.writeHead(401, { 'content-type': 'application/json' });
    response.end(JSON.stringify({ error: 'Backup token required' }));
    return;
  }
  response.writeHead(200, { 'content-type': 'application/gzip' });
  response.end(validGzipBackup);
});

server.listen(0, '127.0.0.1', async () => {
  try {
    await fs.writeFile(readyFile, String(server.address().port));
  } catch (error) {
    server.close();
    throw error;
  }
});
