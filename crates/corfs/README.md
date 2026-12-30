# corfs

Pack a large set of small, unchanging files into one archive, and read any file in it by its path, without extracting — from a local disk, a shared folder, over HTTP or from S3.
This is the Rust library of [CORFS](https://github.com/jumboly/corfs) (Cloud Optimized Read-Only File Store).

```rust
use corfs::{Archive, WriteOptions};

fn main() -> corfs::Result<()> {
    corfs::pack_dir("data".as_ref(), "dataset.corfs".as_ref(), WriteOptions::default())?;

    let archive = Archive::open_mapped("dataset.corfs".as_ref())?;
    if let Some(bytes) = archive.get("map/osaka/roads.shp")? {
        println!("{} bytes", bytes.len()); // borrowed from the mapping, not copied
    }
    for entry in archive.read_dir("map/osaka")? {
        println!("{}", entry.name);
    }
    Ok(())
}
```

`open_mapped` is for a local disk: the file must not be changed while it is open. Use `open_unmapped` on a network file system.

## Features

None is on by default.

| Feature | What it adds |
|---|---|
| `http` | `remote::HttpSource`: read over HTTP range requests, with `Archive::open_remote` |
| `s3` | `Archive::open_url` for `s3://`, `https://` and `http://` URLs, and `remote::S3Source`: read private objects on S3 with signed requests. Includes `http` |

```rust
// corfs = { version = "0.3", features = ["s3"] }
fn main() -> corfs::Result<()> {
    let archive = corfs::Archive::open_url("s3://bucket/path/dataset.corfs")?;
    let bytes = archive.get("map/osaka/roads.shp")?;
    println!("{:?}", bytes.map(|b| b.len()));
    Ok(())
}
```

Reading from S3 needs the permission `s3:GetObject` only (for an object encrypted with SSE-KMS, also [those on the key](https://docs.aws.amazon.com/AmazonS3/latest/API/API_GetObject.html)). Credentials come from the first of these that is set up; if that one fails, the read fails and the rest are not tried:

1. the environment variables `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN` (AWS Lambda);
2. the AWS CLI (`aws login`, `aws sso login`, a profile);
3. the role of the ECS task;
4. the role of the EC2 instance (IMDSv2).

The role of an EKS pod is not found: pass a function in `S3Options::credentials`.
Do not log the target `ureq_proto` of the crate `log` at the level `trace`: it shows session tokens and secret keys.

## Stability

The archive format (version 1) is [specified](https://github.com/jumboly/corfs/blob/main/spec/format.md) (in Japanese) and frozen: later versions keep reading valid version 1 archives. The API of this crate may still change between 0.x versions.

The command-line tool is [`corfs-cli`](https://crates.io/crates/corfs-cli). For C, C++, .NET, Python and GDAL, see the [repository](https://github.com/jumboly/corfs).

## License

Either [MIT](https://github.com/jumboly/corfs/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/jumboly/corfs/blob/main/LICENSE-APACHE), at your option.
