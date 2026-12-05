-- MySQL dump (fixture)
CREATE TABLE `projects` (`id` int, `name` varchar(255), `identifier` varchar(255));
INSERT INTO `projects` VALUES (5,'Demo','demo');
CREATE TABLE `users` (`id` int, `login` varchar(255), `firstname` varchar(255), `lastname` varchar(255));
INSERT INTO `users` VALUES (3,'carol','Carol','C');
CREATE TABLE `kb_categories` (`id` int, `title` varchar(255), `description` text, `parent_id` int, `project_id` int, `lft` int, `rgt` int, `created_at` datetime, `updated_at` datetime);
INSERT INTO `kb_categories` VALUES (1,'Guides',NULL,NULL,5,1,2,'2024-01-01 09:00:00','2024-01-01 09:00:00');
CREATE TABLE `kb_articles` (`id` int, `category_id` int, `project_id` int, `title` varchar(255), `summary` text, `content` text, `author_id` int, `updater_id` int, `version` int, `version_comments` varchar(255), `comments_count` int, `created_at` datetime, `updated_at` datetime) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `kb_articles` VALUES (20,1,5,'It\'s a test','s','Line one\nLine two',3,3,1,'',0,'2024-04-01 10:00:00','2024-04-01 10:00:00');
