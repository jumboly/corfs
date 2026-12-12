using System;
using System.IO;
using System.Net;
using System.Net.Sockets;
using System.Text;
using System.Threading;
using System.Threading.Tasks;

namespace Corfs.Tests
{
    /// <summary>
    /// A minimal HTTP/1.1 server for one object at <c>/t.corfs</c> with Range support, one request per
    /// connection, counting requests. Raw sockets rather than HttpListener: no URL reservation on
    /// Windows and the same behaviour on every runtime.
    /// </summary>
    internal sealed class RangeServer : IDisposable
    {
        private readonly TcpListener _listener;
        private readonly byte[] _data;
        private int _requests;

        public RangeServer(byte[] data)
        {
            _data = data;
            _listener = new TcpListener(IPAddress.Loopback, 0);
            _listener.Start();
            int port = ((IPEndPoint)_listener.LocalEndpoint).Port;
            Url = $"http://127.0.0.1:{port}/t.corfs";
            new Thread(Accept) { IsBackground = true }.Start();
        }

        public string Url { get; }

        public int Requests => Volatile.Read(ref _requests);

        private void Accept()
        {
            while (true)
            {
                TcpClient client;
                try
                {
                    client = _listener.AcceptTcpClient();
                }
                catch (Exception e) when (e is SocketException || e is ObjectDisposedException || e is InvalidOperationException)
                {
                    return; // stopped
                }
                Interlocked.Increment(ref _requests);
                Task.Run(() => Respond(client));
            }
        }

        private void Respond(TcpClient client)
        {
            using (client)
            using (NetworkStream stream = client.GetStream())
            {
                try
                {
                    string? path = null, range = null;
                    var reader = new StreamReader(stream, Encoding.ASCII, false, 1024, leaveOpen: true);
                    string? line = reader.ReadLine();
                    if (line == null)
                    {
                        return;
                    }
                    path = line.Split(' ')[1];
                    while (!string.IsNullOrEmpty(line = reader.ReadLine()))
                    {
                        int colon = line!.IndexOf(':');
                        if (colon > 0 && line.Substring(0, colon).Trim().Equals("range", StringComparison.OrdinalIgnoreCase))
                        {
                            range = line.Substring(colon + 1).Trim();
                        }
                    }
                    long total = _data.Length;
                    if (path != "/t.corfs")
                    {
                        Send(stream, "404 Not Found", "Content-Length: 0", null, 0, 0);
                        return;
                    }
                    long start = -1, end = -1;
                    if (range != null && range.StartsWith("bytes=", StringComparison.Ordinal))
                    {
                        string[] parts = range.Substring(6).Split('-');
                        if (parts.Length == 2 && long.TryParse(parts[0], out start) && long.TryParse(parts[1], out end))
                        {
                            end = Math.Min(end, total - 1);
                        }
                    }
                    if (start < 0 || start > end)
                    {
                        Send(stream, "416 Range Not Satisfiable", $"Content-Range: bytes */{total}\r\nContent-Length: 0", null, 0, 0);
                        return;
                    }
                    int len = (int)(end - start + 1);
                    Send(stream, "206 Partial Content", $"Content-Range: bytes {start}-{end}/{total}\r\nContent-Length: {len}", _data, (int)start, len);
                }
                catch (IOException)
                {
                    // The client went away.
                }
            }
        }

        private static void Send(Stream stream, string status, string headers, byte[]? body, int offset, int count)
        {
            byte[] head = Encoding.ASCII.GetBytes($"HTTP/1.1 {status}\r\n{headers}\r\nConnection: close\r\n\r\n");
            stream.Write(head, 0, head.Length);
            if (body != null)
            {
                stream.Write(body, offset, count);
            }
        }

        public void Dispose() => _listener.Stop();
    }
}
