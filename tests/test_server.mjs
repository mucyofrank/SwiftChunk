import http from "node:http";
import fs from "node:fs";

const port = Number(process.argv[2] || 18999);
const logPath = process.argv[3] || "tests/server_requests.jsonl";
const size = 256 * 1024;
const data = Buffer.alloc(size);
for (let i = 0; i < size; i++) data[i] = i % 251;

fs.writeFileSync(logPath, "");

const server = http.createServer((req, res) => {
  const entry = {
    method: req.method,
    url: req.url,
    cookie: req.headers.cookie || "",
    referer: req.headers.referer || "",
    range: req.headers.range || "",
  };
  fs.appendFileSync(logPath, JSON.stringify(entry) + "\n");

  if (req.url.startsWith("/swiftchunk-e2e-test-file.zip")) {
    res.setHeader("Content-Type", "application/zip");
    res.setHeader("Accept-Ranges", "bytes");
    res.setHeader(
      "Content-Disposition",
      'attachment; filename="swiftchunk-e2e-test-file.zip"'
    );

    if (req.method === "HEAD") {
      res.setHeader("Content-Length", size);
      res.writeHead(200);
      res.end();
      return;
    }

    const range = req.headers.range;
    if (range) {
      const match = /bytes=(\d+)-(\d*)/.exec(range);
      const start = parseInt(match[1], 10);
      const end = match[2] ? Math.min(parseInt(match[2], 10), size - 1) : size - 1;
      res.setHeader("Content-Range", `bytes ${start}-${end}/${size}`);
      res.setHeader("Content-Length", end - start + 1);
      res.writeHead(206);
      res.end(data.subarray(start, end + 1));
      return;
    }

    res.setHeader("Content-Length", size);
    res.writeHead(200);
    res.end(data);
    return;
  }

  res.writeHead(404);
  res.end("not found");
});

server.listen(port, "127.0.0.1", () => {
  console.log(`test server listening on 127.0.0.1:${port}`);
});
