#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn reports_waiting_frames_and_truncation_in_order() {
        let mut output = Vec::new();
        super::demonstrate(&mut output).await.unwrap();
        let output = String::from_utf8(output).unwrap();
        let lines: Vec<_> = output.lines().collect();
        assert!(lines[0].starts_with("Frame 1 hex: 00 00"));
        assert_eq!(
            &lines[1..],
            &[
                "Waiting: incomplete length prefix",
                "Decoded frame 1: Hello at (7, 2)",
                "Waiting: incomplete frame 2 payload",
                "Decoded frame 2: Chào at (3, 4)",
                "EOF: truncated frame rejected (UnexpectedEof)",
            ]
        );
    }
}
