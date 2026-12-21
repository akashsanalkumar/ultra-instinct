//! Protocol engines. HTTP/HTTPS is the base everything else (HLS, yt-dlp direct URLs) uses.
pub mod dash;
pub mod ftp;
pub mod hls;
pub mod http;
pub mod media;
