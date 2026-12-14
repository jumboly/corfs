using System;
using System.Text;
using Corfs;

using var archive = CorfsArchive.OpenMapped(args[0]);
byte[] data = archive.ReadAllBytes("data/readme.txt");
Console.Write(Encoding.UTF8.GetString(data));
Console.WriteLine($"{archive.FileCount} files");
