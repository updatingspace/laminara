use laminara_core::identity::{DeviceResult, IdentityClient, LoginIntent};

#[tokio::main]
async fn main() {
    let site = "https://universe.updspace.com";
    let client = IdentityClient::new(site).unwrap().approve_at(site).unwrap();
    for intent in [LoginIntent::SignIn, LoginIntent::AddAccount] {
        let session = client.begin(intent).await.unwrap();
        assert_eq!(session.expires_in, 180);
        tokio::time::sleep(std::time::Duration::from_secs(session.interval + 1)).await;
        assert!(matches!(client.result(&session.device_code).await.unwrap(), DeviceResult::Pending));
        client.cancel(&session.device_code).await.unwrap();
        assert!(matches!(client.result(&session.device_code).await.unwrap(), DeviceResult::Cancelled));
        println!("begin, verify origin, pending, cancel: OK");
    }
}
